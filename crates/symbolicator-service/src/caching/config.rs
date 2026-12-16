use std::fmt;

/// All known cache names.
#[derive(Debug, Clone, Copy)]
pub enum CacheName {
    Objects,
    ObjectMeta,
    Auxdifs,
    Il2cpp,
    WasmSourceMaps,
    Symcaches,
    Cficaches,
    PpdbCaches,
    SourceMapCaches,
    SourceFiles,
    Diagnostics,
    Proguard,
    SourceIndex,
    Attachments,
}

impl CacheName {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Objects => "objects",
            Self::ObjectMeta => "object_meta",
            Self::Auxdifs => "auxdifs",
            Self::Il2cpp => "il2cpp",
            Self::WasmSourceMaps => "wasm_sourcemaps",
            Self::Symcaches => "symcaches",
            Self::Cficaches => "cficaches",
            Self::PpdbCaches => "ppdb_caches",
            Self::SourceMapCaches => "sourcemap_caches",
            Self::SourceFiles => "sourcefiles",
            Self::Diagnostics => "diagnostics",
            Self::Proguard => "proguard",
            Self::SourceIndex => "source_index",
            Self::Attachments => "attachments",
        }
    }
}

impl fmt::Display for CacheName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}
