use std::collections::{BTreeMap, HashMap};
use std::iter;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use async_trait::async_trait;
use jiff::Timestamp;
use minidump::system_info::{Cpu, Os};
use minidump::{MinidumpContext, MinidumpModuleList, MinidumpSystemInfo};
use minidump::{MinidumpModule, Module};
use minidump_processor::ProcessState;
use minidump_unwind::{
    FileError, FileKind, FillSymbolError, FrameSymbolizer, FrameTrust, FrameWalker, StackFrame,
    SymbolFile, SymbolProvider,
};
use sentry::types::DebugId;
use sentry::{Hub, SentryFutureExt};
use serde::{Deserialize, Serialize};
use symbolic::common::register::Register;
use symbolic::common::{Arch, ByteView, CpuFamily};
use symbolicator_service::cogs::{AppFeature, Category, Cogs};
use symbolicator_service::metric;
use symbolicator_service::types::{FrameOrder, ObjectFileStatus, RawObjectInfo, Scope};
use symbolicator_service::utils::hex::HexValue;
use symbolicator_sources::{ObjectId, ObjectType, SourceConfig};
use tokio::sync::Notify;

use crate::caches::cficaches::{CfiCacheActor, CfiModuleInfo, FetchCfiCache, FetchedCfiCache};
use crate::caches::derived::DerivedCache;
use crate::caches::symcaches::{FetchSymCache, OwnedSymCache, SymCacheActor};
use crate::interface::{
    CompleteObjectInfo, CompletedSymbolicationResponse, ProcessMinidump, RawFrame, RawStacktrace,
    Registers, RewriteRules, SymbolicateStacktraces, SystemInfo,
};
use crate::metrics::StacktraceOrigin;

use super::minidump_stacktraces::parse_stacktraces_from_minidump;
use super::module_lookup::object_file_status_from_cache_contents;
use super::symbolicate::SymbolicationActor;

type Minidump = minidump::Minidump<'static, ByteView<'static>>;

#[derive(Debug, Serialize, Deserialize)]
struct StackWalkMinidumpResult {
    modules: Vec<CompleteObjectInfo>,
    stacktraces: Vec<RawStacktrace>,
    minidump_state: MinidumpState,
    duration: std::time::Duration,
}

/// Contains some meta-data about a minidump.
///
/// The minidump meta-data contained here is extracted in the [`stackwalk`]
/// function and merged into the final symbolication result.
///
/// A few more convenience methods exist to help with building the symbolication results.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct MinidumpState {
    timestamp: Timestamp,
    system_info: SystemInfo,
    crashed: bool,
    crash_reason: String,
    assertion: String,
}

impl MinidumpState {
    fn from_process_state(process_state: &ProcessState) -> Self {
        let info = &process_state.system_info;

        let cpu_arch = match info.cpu {
            minidump::system_info::Cpu::X86 => Arch::X86,
            minidump::system_info::Cpu::X86_64 => Arch::Amd64,
            minidump::system_info::Cpu::Ppc => Arch::Ppc,
            minidump::system_info::Cpu::Ppc64 => Arch::Ppc64,
            minidump::system_info::Cpu::Arm => Arch::Arm,
            minidump::system_info::Cpu::Arm64 => Arch::Arm64,
            minidump::system_info::Cpu::Mips => Arch::Mips,
            minidump::system_info::Cpu::Mips64 => Arch::Mips64,
            arch => {
                let msg = format!("Unknown minidump arch: {arch}");
                sentry::capture_message(&msg, sentry::Level::Error);
                Arch::Unknown
            }
        };

        MinidumpState {
            timestamp: process_state
                .time
                .try_into()
                .unwrap_or(Timestamp::UNIX_EPOCH),
            system_info: SystemInfo {
                os_name: normalize_minidump_os_name(info.os).to_owned(),
                os_version: info.os_version.clone().unwrap_or_default(),
                os_build: info.os_build.clone().unwrap_or_default(),
                cpu_arch,
                device_model: String::default(),
            },
            crashed: process_state.crashed(),
            crash_reason: process_state
                .exception_info
                .as_ref()
                .map(|info| format!("{} / {:#x}", info.reason, info.address.0))
                .unwrap_or_default(),
            assertion: process_state.assertion.clone().unwrap_or_default(),
        }
    }

    /// Merges this meta-data into a symbolication result.
    ///
    /// This updates the `response` with the meta-data contained.
    fn merge_into(mut self, response: &mut CompletedSymbolicationResponse) {
        if self.system_info.cpu_arch == Arch::Unknown {
            self.system_info.cpu_arch = response
                .modules
                .iter()
                .map(|object| object.arch)
                .find(|arch| *arch != Arch::Unknown)
                .unwrap_or_default();
        }

        response.timestamp = Some(self.timestamp);
        response.system_info = Some(self.system_info);
        response.crashed = Some(self.crashed);
        response.crash_reason = Some(self.crash_reason);
        response.assertion = Some(self.assertion);
    }
}

/// The Key that is used for looking up the [`Module`] in the per-stackwalk CFI / computation cache.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct LookupKey {
    base_addr: u64,
    size: u64,
}

impl LookupKey {
    /// Creates a new lookup key for the given [`Module`].
    fn new(module: &dyn Module) -> Self {
        Self {
            base_addr: module.base_address(),
            size: module.size(),
        }
    }
}

#[derive(Clone)]
enum LazyCfiCache {
    Fetched(Arc<FetchedCfiCache>),
    Fetching(Arc<Notify>),
}

/// A [`FrameWalker`] that records the CFA and return address computed from CFI.
struct RecordingWalker<'a> {
    inner: &'a mut (dyn FrameWalker + Send),
    cfa: Option<u64>,
    ra: Option<u64>,
}

impl FrameWalker for RecordingWalker<'_> {
    fn get_instruction(&self) -> u64 {
        self.inner.get_instruction()
    }

    fn has_grand_callee(&self) -> bool {
        self.inner.has_grand_callee()
    }

    fn get_grand_callee_parameter_size(&self) -> u32 {
        self.inner.get_grand_callee_parameter_size()
    }

    fn get_register_at_address(&self, address: u64) -> Option<u64> {
        self.inner.get_register_at_address(address)
    }

    fn get_callee_register(&self, name: &str) -> Option<u64> {
        self.inner.get_callee_register(name)
    }

    fn set_caller_register(&mut self, name: &str, val: u64) -> Option<()> {
        self.inner.set_caller_register(name, val)
    }

    fn clear_caller_register(&mut self, name: &str) {
        self.inner.clear_caller_register(name)
    }

    fn set_cfa(&mut self, val: u64) -> Option<()> {
        self.cfa = Some(val);
        self.inner.set_cfa(val)
    }

    fn set_ra(&mut self, val: u64) -> Option<()> {
        self.ra = Some(val);
        self.inner.set_ra(val)
    }

    fn set_cfi_rules_start_address(&mut self, addr: Option<u64>) {
        self.inner.set_cfi_rules_start_address(addr)
    }
}

/// Unwinds one frame using CFI, rejecting ARM64 results that do not leave the current frame.
///
/// Compact unwind info without an opcode for a function yields the rule `.cfa: sp .ra: x30`. If
/// the context was captured right after a call returned, or by a function that stores `lr` as `pc`
/// (such as Crashpad's `CaptureContext`), `pc` equals `lr` and this rule computes the frame it
/// started from. `rust-minidump` ends the stack trace at such a frame. Returning `None` instead
/// makes it fall back to the frame pointer.
fn walk_frame_with_cfi(
    symbol_file: &SymbolFile,
    cpu: Cpu,
    module: &(dyn Module + Sync),
    walker: &mut (dyn FrameWalker + Send),
) -> Option<()> {
    if cpu != Cpu::Arm64 {
        return symbol_file.walk_frame(module, walker);
    }

    let callee_sp = walker.get_callee_register("sp");
    let callee_pc = walker.get_callee_register("pc");

    let mut walker = RecordingWalker {
        inner: walker,
        cfa: None,
        ra: None,
    };
    symbol_file.walk_frame(module, &mut walker)?;

    let is_same_frame = walker.cfa == callee_sp && walker.ra == callee_pc;
    (!is_same_frame).then_some(())
}

/// A [`SymbolProvider`] that uses a [`CfiCacheActor`] to fetch
/// CFI for stackwalking.
///
/// An instance of this type is always used to stackwalk one particular minidump.
struct SymbolicatorSymbolProvider {
    /// The scope of the stackwalking request.
    scope: Scope,
    /// The sources from which to fetch CFI.
    sources: Arc<[SourceConfig]>,
    /// The object type of the minidump to stackwalk.
    object_type: ObjectType,
    /// The CPU architecture of the minidump to stackwalk.
    cpu: Cpu,
    /// The actor used for fetching CFI.
    cficache_actor: CfiCacheActor,
    /// The actor used for fetching symcaches.
    ///
    /// Note that debug information is currently _not_ used to symbolicate frames
    /// during stackwalking (which `rust-minidump` supports in principle). Rather,
    /// we use it as a sanity check for `rust-minidump`'s stackwalker. See the
    /// implementation of `fill_symbol` for details.
    symcache_actor: SymCacheActor,
    /// The debug ID of the first module in the minidump
    /// (by address).
    ///
    /// This is used in conjunction with `rewrite_first_module`
    /// to rewrite the first module's debug file.
    first_module_debug_id: Option<DebugId>,
    /// Rules to rewrite the first module's debug file.
    ///
    /// Note that the debug file is "rewritten" only for the
    /// purpose of the lookup. The file name in the minidump itself
    /// is unaffected.
    rewrite_first_module: RewriteRules,
    /// An internal database of loaded CFI.
    cficaches: Mutex<HashMap<LookupKey, LazyCfiCache>>,
    /// Whether to extract variables
    extract_variables: bool,
}

impl SymbolicatorSymbolProvider {
    fn object_id_from_module(&self, module: &dyn Module) -> ObjectId {
        let code_file = non_empty_file_name(&module.code_file());
        let mut debug_file = module.debug_file().as_deref().and_then(non_empty_file_name);

        // Rewrite the first module's debug file according to the configured rewrite rules.
        if module.debug_identifier() == self.first_module_debug_id
            && let Some(new_debug_file) = debug_file
                .as_ref()
                .and_then(|debug_file| self.rewrite_first_module.rewrite(debug_file))
        {
            debug_file = Some(new_debug_file);
        }

        ObjectId {
            code_id: module.code_identifier(),
            code_file,
            debug_id: module.debug_identifier(),
            debug_file,
            debug_checksum: None,
            object_type: self.object_type,
        }
    }

    /// Fetches CFI for the given module, parses it into a `SymbolFile`, and stores it internally.
    async fn load_cfi_module(&self, module: &(dyn Module + Sync)) -> Arc<FetchedCfiCache> {
        let key = LookupKey::new(module);

        loop {
            // FIXME: ideally, we would like to only lock once here, but the borrow checker does not
            // understand that `drop()`-ing the guard before the `notified().await` does not hold
            // the guard across an `await` point.
            // Currently, it still thinks it does, and makes the resulting future `!Send`.
            // We will therefore double-lock again in the `None` branch.
            let entry = self.cficaches.lock().unwrap().get(&key).cloned();
            match entry {
                Some(LazyCfiCache::Fetched(cficache)) => return cficache,
                Some(LazyCfiCache::Fetching(notify)) => {
                    // unlock, wait and then try again
                    notify.notified().await;
                }
                None => {
                    // insert a notifier for concurrent accesses, then go on to actually fetch
                    let mut cficaches = self.cficaches.lock().unwrap();
                    cficaches.insert(key.clone(), LazyCfiCache::Fetching(Arc::new(Notify::new())));
                    break;
                }
            }
        }

        let sources = self.sources.clone();
        let scope = self.scope.clone();
        let identifier = self.object_id_from_module(module);

        let cficache = self
            .cficache_actor
            .fetch(FetchCfiCache {
                object_type: self.object_type,
                identifier,
                sources,
                scope,
            })
            // NOTE: this `bind_hub` is important!
            // `load_cfi_module` is being called concurrently from `rust-minidump` via
            // `join_all`. We do need proper isolation of any async task that might
            // manipulate any Sentry scope.
            .bind_hub(Hub::new_from_top(Hub::current()))
            .await;

        let cficache = Arc::new(cficache);
        let mut cficaches = self.cficaches.lock().unwrap();
        if let Some(LazyCfiCache::Fetching(notify)) =
            cficaches.insert(key, LazyCfiCache::Fetched(cficache.clone()))
        {
            notify.notify_waiters();
        }
        cficache
    }

    /// Fetches debug info for the given module and parses it into a `SymCache`.
    async fn load_symcache(&self, module: &(dyn Module + Sync)) -> DerivedCache<OwnedSymCache> {
        let sources = self.sources.clone();
        let scope = self.scope.clone();
        let identifier = self.object_id_from_module(module);

        self.symcache_actor
            .fetch(FetchSymCache {
                object_type: self.object_type,
                identifier,
                sources,
                scope,
                extract_variables: self.extract_variables,
            })
            // NOTE: this `bind_hub` is important!
            // `load_symcache` is being called concurrently from `rust-minidump` via
            // `join_all`. We do need proper isolation of any async task that might
            // manipulate any Sentry scope.
            .bind_hub(Hub::new_from_top(Hub::current()))
            .await
    }

    /// Try to validate the given frame's instruction address against the CFI for the module
    /// (if we have it).
    ///
    /// Returns `false` if we have CFI for the module, but that CFI doesn't cover the frame's
    /// instruction address. Returns `true` in any other case.
    ///
    /// This helps the `rust-minidump`'s stack-walker to make better decisions.
    /// If the successfully loaded CFI unwind info can not find the potential instruction
    /// the passed instruction is most likely not a valid instruction from this module.
    /// But since the instruction maps into the range of this module, we know it cannot
    /// be part of a different module either -> it's not a valid instruction.
    ///
    /// See: <https://github.com/rust-minidump/rust-minidump/blob/32e01a0e54d987025aa64486ebc4154f7f6b16d2/minidump-unwind/src/lib.rs#L865-L877>
    async fn check_frame_by_cfi(
        &self,
        module: &(dyn Module + Sync),
        frame: &mut (dyn FrameSymbolizer + Send),
    ) -> bool {
        // This function is being called (through `fill_symbol`) for every context frame,
        // regardless if any stack walking happens.
        // In contrast, `walk_frame` below will be skipped in case the minidump
        // does not contain any actionable stack memory that would allow stack walking.
        // Loading this module here means we will be able to backfill a possibly missing
        // debug_id/file.
        let cfi_module = self.load_cfi_module(module).await;

        if let Ok(Some(cached)) = &cfi_module.cache {
            let cfi = &cached.0.cfi_stack_info;
            let instruction = frame.get_instruction() - module.base_address();

            if !cfi.is_empty() && cfi.get(instruction).is_none() {
                // We definitely do have CFI information loaded, but the given instruction does not
                // map to any stack frame info.
                return false;
            }
        }

        true
    }

    /// Try to validate the given frame's instruction address against the debug information
    /// for the module (if we have it).
    ///
    /// Returns `false` if we have debug info for the module, but that debug info doesn't cover the frame's
    /// instruction address. Returns `true` in any other case.
    ///
    /// This helps the `rust-minidump`'s stack-walker to make better decisions.
    /// If the successfully loaded symcache can not find the potential instruction
    /// the passed instruction is most likely not a valid instruction from this module.
    /// But since the instruction maps into the range of this module, we know it cannot
    /// be part of a different module either -> it's not a valid instruction.
    ///
    /// See: <https://github.com/rust-minidump/rust-minidump/blob/32e01a0e54d987025aa64486ebc4154f7f6b16d2/minidump-unwind/src/lib.rs#L865-L877>
    async fn check_frame_by_symbol_info(
        &self,
        module: &(dyn Module + Sync),
        frame: &mut (dyn FrameSymbolizer + Send),
    ) -> bool {
        let symcache = self.load_symcache(module).await;

        if let Ok(cached) = &symcache.cache {
            let instruction = frame.get_instruction() - module.base_address();

            if cached.get().lookup(instruction).next().is_none() {
                // We definitely do have symbol information loaded, but the given instruction does not
                // map to any symbol info.
                return false;
            }
        }

        true
    }
}

#[async_trait]
impl SymbolProvider for SymbolicatorSymbolProvider {
    async fn fill_symbol(
        &self,
        module: &(dyn Module + Sync),
        frame: &mut (dyn FrameSymbolizer + Send),
    ) -> Result<(), FillSymbolError> {
        if self.check_frame_by_cfi(module, frame).await
            || self.check_frame_by_symbol_info(module, frame).await
        {
            // If either CFI or symbol info does not reject the frame, return an error here to signal that
            // we have no useful symbol information to contribute. Doing nothing would stop the stack scanning prematurely.
            Err(FillSymbolError {})
        } else {
            // To indicate a that a potential instruction is not valid, we can return success
            // here but also not fill in the symbol name. This will cause `rust-minidump`'s stack
            // scanner to disregard the frame.
            Ok(())
        }
    }

    async fn walk_frame(
        &self,
        module: &(dyn Module + Sync),
        walker: &mut (dyn FrameWalker + Send),
    ) -> Option<()> {
        let cfi_module = self.load_cfi_module(module).await;
        let cfi_item = cfi_module.cache.as_ref().ok()?.as_ref()?;
        walk_frame_with_cfi(&cfi_item.0, self.cpu, module, walker)
    }

    async fn get_file_path(
        &self,
        _module: &(dyn Module + Sync),
        _kind: FileKind,
    ) -> Result<PathBuf, FileError> {
        Err(FileError::NotFound)
    }
}

fn object_info_from_minidump_module(ty: ObjectType, module: &MinidumpModule) -> CompleteObjectInfo {
    // Some modules are not objects but rather fonts or JIT areas or other mmapped files
    // which we don't care about.  These may not have complete information so map these to
    // our schema by converting to None when needed.
    let code_id = module
        .code_identifier()
        .filter(|code_id| !code_id.is_nil())
        .map(|code_id| code_id.to_string().to_lowercase());
    let code_file = non_empty_file_name(&module.code_file());
    let debug_file = module.debug_file().as_deref().and_then(non_empty_file_name);

    CompleteObjectInfo::from(RawObjectInfo {
        ty,
        code_id,
        code_file,
        debug_id: module.debug_identifier().map(|c| c.breakpad().to_string()),
        debug_file,
        debug_checksum: None,
        image_addr: HexValue(module.base_address()),
        image_size: match module.size() {
            0 => None,
            size => Some(size),
        },
    })
}

async fn stackwalk(
    cficaches: CfiCacheActor,
    symcaches: SymCacheActor,
    minidump: &Minidump,
    scope: Scope,
    sources: Arc<[SourceConfig]>,
    rewrite_first_module: RewriteRules,
    extract_variables: bool,
) -> Result<StackWalkMinidumpResult> {
    // Stackwalk the minidump.
    let duration = Instant::now();
    let system_info = minidump
        .get_stream::<MinidumpSystemInfo>()
        .map_err(|_| minidump_processor::ProcessError::MissingSystemInfo)?;
    let ty = match system_info.os {
        Os::Windows => ObjectType::Pe,
        Os::MacOs | Os::Ios => ObjectType::Macho,
        Os::Linux | Os::Solaris | Os::Android => ObjectType::Elf,
        _ => ObjectType::Unknown,
    };
    let first_module_debug_id =
        minidump
            .get_stream::<MinidumpModuleList>()
            .ok()
            .and_then(|modules| {
                let m = modules.by_addr().next()?;
                m.debug_identifier()
            });
    let provider = SymbolicatorSymbolProvider {
        scope,
        sources,
        object_type: ty,
        cpu: system_info.cpu,
        cficache_actor: cficaches,
        symcache_actor: symcaches,
        first_module_debug_id,
        rewrite_first_module,
        cficaches: Default::default(),
        extract_variables,
    };
    let process_state = minidump_processor::process_minidump(minidump, &provider).await?;
    let duration = duration.elapsed();

    let minidump_state = MinidumpState::from_process_state(&process_state);
    let cpu_family = minidump_state.system_info.cpu_arch.cpu_family();

    // Finally iterate through the threads and build the stacktraces to
    // return, marking modules as used when they are referenced by a frame.
    let requesting_thread_index: Option<usize> = process_state.requesting_thread;
    let threads = process_state.threads;
    let mut stacktraces = Vec::with_capacity(threads.len());
    for (index, thread) in threads.into_iter().enumerate() {
        let registers = match thread.frames.first() {
            Some(frame) => map_symbolic_registers(&frame.context),
            None => Registers::new(),
        };

        // We trim stack traces to 256 frames from the top. A similar limit is also in place in
        // relay / store normalization, so any excess frames will be thrown away by Sentry anyway.
        let frames = with_cfas(thread.frames)
            .take(256)
            .map(|(frame, cfa)| {
                let package = frame
                    .module
                    .and_then(|module| non_empty_file_name(&module.code_file()));

                RawFrame {
                    instruction_addr: HexValue(frame.resume_address),
                    package,
                    trust: frame.trust.into(),
                    registers: frame
                        .context
                        .valid_registers()
                        .filter_map(|(name, value)| {
                            Some((typed_register(cpu_family, name)?, HexValue(value)))
                        })
                        .collect(),
                    cfa,
                    ..RawFrame::default()
                }
            })
            .collect();

        stacktraces.push(RawStacktrace {
            is_requesting: requesting_thread_index.map(|r| r == index),
            thread_name: thread.thread_name,
            thread_id: Some(thread.thread_id.into()),
            registers,
            frames,
        });
    }

    // Start building the module list for the symbolication response.
    // After stackwalking, `provider.cficaches` contains entries for exactly
    // those modules that were referenced by some stack frame in the minidump.
    let mut modules = vec![];
    let mut cficaches = provider.cficaches.into_inner().unwrap();
    for module in process_state.modules.by_addr() {
        let key = LookupKey::new(module);

        // Discard modules that weren't used and don't have any valid id to go by.
        let debug_id = module.debug_identifier();
        let code_id = module.code_identifier();
        if !cficaches.contains_key(&key) && debug_id.is_none() && code_id.is_none() {
            continue;
        }

        let mut obj_info = object_info_from_minidump_module(ty, module);

        let unwind_status = match cficaches.remove(&key) {
            Some(LazyCfiCache::Fetched(cfi_module)) => {
                let cfi_module = Arc::into_inner(cfi_module).unwrap();
                obj_info.features.merge(cfi_module.features);
                // NOTE: minidump stackwalking is the first thing that happens to a request,
                // hence the current candidate list is empty.
                obj_info.candidates = cfi_module.candidates;

                // if the debug_id/file is empty, it might be possible to
                // backfill that using the reference in the executable file.
                if let Ok(Some(cfi_item)) = &cfi_module.cache
                    && let Some(cfi_module_info) = &cfi_item.1
                {
                    maybe_backfill_debugid(&mut obj_info.raw, cfi_module_info);
                }

                object_file_status_from_cache_contents(&cfi_module.cache)
            }
            _ => ObjectFileStatus::Unused,
        };
        obj_info.unwind_status = Some(unwind_status);

        metric!(
            counter("symbolication.unwind_status") += 1,
            "status" => obj_info.unwind_status.unwrap_or(ObjectFileStatus::Unused).name(),
        );

        modules.push(obj_info);
    }

    Ok(StackWalkMinidumpResult {
        modules,
        stacktraces,
        minidump_state,
        duration,
    })
}

fn maybe_backfill_debugid(info: &mut RawObjectInfo, cfi_module: &CfiModuleInfo) {
    if info.debug_id.is_none() {
        info.debug_id = Some(cfi_module.debug_id.to_string());
    }
    if info.debug_file.is_none() {
        info.debug_file = Some(cfi_module.debug_file.clone());
    }
}

impl SymbolicationActor {
    pub async fn process_minidump(
        &self,
        request: ProcessMinidump,
    ) -> Result<CompletedSymbolicationResponse> {
        let cogs = Cogs::global();
        let feature = AppFeature::MinidumpStackwalk;
        let (request, state) = cogs
            .measure_cpu_time(
                feature,
                Some(Category::Stackwalk),
                self.stackwalk_minidump(request),
            )
            .await?;

        let mut response = cogs
            .measure_cpu_time(
                feature,
                Some(Category::Symbolication),
                self.symbolicate(request),
            )
            .await?;
        state.merge_into(&mut response);

        Ok(response)
    }

    #[tracing::instrument(skip_all)]
    async fn stackwalk_minidump(
        &self,
        request: ProcessMinidump,
    ) -> Result<(SymbolicateStacktraces, MinidumpState)> {
        let ProcessMinidump {
            platform,
            scope,
            minidump_file,
            sources,
            rewrite_first_module,
            extract_variables,
            apply_source_server_info,
            cache_minidump,
        } = request;

        let bv = self
            .get_attachment(&scope, minidump_file, cache_minidump)
            .await?;

        let len = bv.len();
        tracing::debug!("Processing minidump ({} bytes)", len);
        metric!(distribution("minidump.upload.size") = len as f64);

        let minidump = Minidump::read(bv)?;

        let StackWalkMinidumpResult {
            modules,
            mut stacktraces,
            minidump_state,
            duration,
        } = stackwalk(
            self.cficaches.clone(),
            self.symcaches.clone(),
            &minidump,
            scope.clone(),
            sources.clone(),
            rewrite_first_module.clone(),
            extract_variables,
        )
        .await?;

        metric!(timer("minidump.stackwalk.duration") = duration);

        match parse_stacktraces_from_minidump(&minidump) {
            Ok(Some(client_stacktraces)) => {
                merge_clientside_with_processed_stacktraces(&mut stacktraces, client_stacktraces)
            }
            Err(e) => tracing::error!("invalid minidump extension: {}", e),
            _ => (),
        }

        let request = SymbolicateStacktraces {
            platform,
            modules,
            scope,
            sources,
            origin: StacktraceOrigin::Minidump,
            signal: None,
            stacktraces,
            apply_source_context: true,
            rewrite_first_module,
            frame_order: FrameOrder::CalleeFirst,
            extract_variables,
            memory: Some(Arc::new(minidump)),
            apply_source_server_info,
        };

        Ok((request, minidump_state))
    }
}

/// Merges the stacktraces processed via rust-minidump with the ones captured on the client.
///
/// For now, this means we will prefer the client-side stack trace over the processed one, but in
/// the future we could be a bit smarter about what to do.
fn merge_clientside_with_processed_stacktraces(
    processed_stacktraces: &mut [RawStacktrace],
    clientside_stacktraces: Vec<RawStacktrace>,
) {
    let mut client_traces_by_id: HashMap<_, _> = clientside_stacktraces
        .into_iter()
        .filter_map(|trace| trace.thread_id.map(|thread_id| (thread_id, trace)))
        .collect();

    for thread in processed_stacktraces {
        if let Some(thread_id) = thread.thread_id
            && let Some(client_thread) = client_traces_by_id.remove(&thread_id)
        {
            // NOTE: we could gather all kinds of metrics here, as in:
            // - are we finding more or less frames via CFI?
            // - how many frames are the same
            // - etc.
            // We could also be a lot smarter about which threads/frames we chose. For now we
            // will just always prefer client-side stack traces
            if !client_thread.frames.is_empty() {
                thread.frames = client_thread.frames;
            }
        }
    }
}

/// Pairs each frame with its Canonical Frame Address (CFA).
///
/// The CFA of a frame is the caller's stack pointer at the call site. When the caller was unwound
/// using CFI, rust-minidump sets the caller's stack pointer to the evaluated CFA, so we can read
/// it from the caller's context. For other trust levels, the caller's stack pointer is a guess
/// that can be wrong, which would produce wrong variable values, so the CFA is `None`. The
/// outermost frame has no caller, and thus no CFA.
fn with_cfas(frames: Vec<StackFrame>) -> impl Iterator<Item = (StackFrame, Option<u64>)> {
    let mut frames = frames.into_iter().peekable();
    iter::from_fn(move || {
        let frame = frames.next()?;
        let cfa = frames
            .peek()
            .filter(|caller| caller.trust == FrameTrust::CallFrameInfo)
            .map(|caller| caller.context.get_stack_pointer());
        Some((frame, cfa))
    })
}

fn map_symbolic_registers(context: &MinidumpContext) -> BTreeMap<String, HexValue> {
    context
        .valid_registers()
        .map(|(reg, val)| (reg.to_owned(), HexValue(val)))
        .collect()
}

fn normalize_minidump_os_name(os: Os) -> &'static str {
    // Be aware that MinidumpState::object_type matches on names produced here.
    match os {
        Os::Windows => "Windows",
        Os::MacOs => "macOS",
        Os::Ios => "iOS",
        Os::Linux => "Linux",
        Os::Solaris => "Solaris",
        Os::Android => "Android",
        Os::Ps3 => "PS3",
        Os::NaCl => "NaCl",
        Os::Unknown(_) => "",
    }
}

/// Returns an owned version of `file_name`, or `None` if it is empty.
fn non_empty_file_name(file_name: &str) -> Option<String> {
    if file_name.is_empty() {
        return None;
    }
    Some(file_name.to_owned())
}

/// Get the [`Register`] from a register name for a given CPU family.
///
/// This basically just calls [`Register::try_from_name`] and logs failures as errors.
fn typed_register(cpu_family: CpuFamily, name: &str) -> Option<Register> {
    let register = Register::try_from_name(cpu_family, name);

    if register.is_none() {
        tracing::debug!("failed to parse register {name:?} for cpu family {cpu_family:?}");
    }

    register
}

#[cfg(test)]
mod tests {
    use minidump::format::{CONTEXT_AMD64, CONTEXT_ARM64};
    use minidump::{MinidumpMemory, MinidumpRawContext, UnifiedMemory};
    use minidump_unwind::CallStack;

    use super::*;

    struct CfiSymbolProvider(SymbolFile);

    #[async_trait]
    impl SymbolProvider for CfiSymbolProvider {
        async fn fill_symbol(
            &self,
            _module: &(dyn Module + Sync),
            _frame: &mut (dyn FrameSymbolizer + Send),
        ) -> Result<(), FillSymbolError> {
            Err(FillSymbolError {})
        }

        async fn walk_frame(
            &self,
            module: &(dyn Module + Sync),
            walker: &mut (dyn FrameWalker + Send),
        ) -> Option<()> {
            walk_frame_with_cfi(&self.0, Cpu::Arm64, module, walker)
        }

        async fn get_file_path(
            &self,
            _module: &(dyn Module + Sync),
            _kind: FileKind,
        ) -> Result<PathBuf, FileError> {
            Err(FileError::NotFound)
        }
    }

    /// Walks an ARM64 stack with two frame records, starting in a function whose CFI rule is
    /// `.cfa: sp .ra: x30`.
    async fn walk_arm64_stack(pc: u64, lr: u64) -> Vec<(FrameTrust, u64)> {
        const STACK_BASE: u64 = 0x8000_0000;

        // Frame records are pairs of the caller's frame pointer and the return address.
        let stack: Vec<u8> = [0, 0, STACK_BASE + 0x20, 0x4000_3050, 0, 0x4000_4050, 0, 0]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect();
        let memory = MinidumpMemory {
            desc: Default::default(),
            base_address: STACK_BASE,
            size: stack.len() as u64,
            bytes: &stack,
            endian: scroll::LE,
        };

        let mut context = CONTEXT_ARM64 {
            pc,
            sp: STACK_BASE,
            ..Default::default()
        };
        context.iregs[29] = STACK_BASE + 0x10;
        context.iregs[30] = lr;
        let context = MinidumpContext::from_raw(MinidumpRawContext::Arm64(context));

        let symbols = b"MODULE mac arm64 000000000000000000000000000000000 module\n\
            STACK CFI INIT 2000 100 .cfa: sp .ra: x30\n";
        let provider = CfiSymbolProvider(SymbolFile::from_bytes(symbols).unwrap());
        let modules = MinidumpModuleList::from_modules(vec![MinidumpModule::new(
            0x4000_0000,
            0x10000,
            "module",
        )]);
        let system_info = minidump_unwind::SystemInfo {
            os: Os::MacOs,
            os_version: None,
            os_build: None,
            cpu: Cpu::Arm64,
            cpu_info: None,
            cpu_microcode_version: None,
            cpu_count: 1,
        };

        let mut call_stack = CallStack::with_context(context);
        minidump_unwind::walk_stack(
            0,
            (),
            &mut call_stack,
            Some(UnifiedMemory::Memory(&memory)),
            &modules,
            &system_info,
            &provider,
        )
        .await;

        call_stack
            .frames
            .iter()
            .map(|frame| (frame.trust, frame.resume_address))
            .collect()
    }

    #[tokio::test]
    async fn test_arm64_cfi_same_frame_uses_frame_pointer() {
        let frames = walk_arm64_stack(0x4000_2050, 0x4000_2050).await;

        assert_eq!(
            frames,
            [
                (FrameTrust::Context, 0x4000_2050),
                (FrameTrust::FramePointer, 0x4000_3050),
                (FrameTrust::FramePointer, 0x4000_4050),
            ]
        );
    }

    #[tokio::test]
    async fn test_arm64_cfi_leaf_uses_link_register() {
        let frames = walk_arm64_stack(0x4000_2050, 0x4000_5050).await;

        assert_eq!(
            frames[..2],
            [
                (FrameTrust::Context, 0x4000_2050),
                (FrameTrust::CallFrameInfo, 0x4000_5050),
            ]
        );
    }

    fn frame(trust: FrameTrust, rsp: u64) -> StackFrame {
        let context = MinidumpContext::from_raw(MinidumpRawContext::Amd64(CONTEXT_AMD64 {
            rsp,
            ..Default::default()
        }));
        StackFrame::from_context(context, trust)
    }

    #[test]
    fn test_cfa_requires_cfi_caller() {
        let frames = vec![
            frame(FrameTrust::Context, 0x1000),
            frame(FrameTrust::CallFrameInfo, 0x1010),
            frame(FrameTrust::FramePointer, 0x1020),
            frame(FrameTrust::Scan, 0x1030),
            frame(FrameTrust::CallFrameInfo, 0x1040),
        ];

        let cfas: Vec<_> = with_cfas(frames).map(|(_, cfa)| cfa).collect();
        assert_eq!(cfas, [Some(0x1010), None, None, Some(0x1040), None]);
    }
}
