use std::sync::Arc;

use serde_json::json;
use symbolicator_native::interface::{AttachmentFile, CompletedSymbolicationResponse};
use symbolicator_service::types::Scope;
use symbolicator_sources::SourceConfig;

use crate::{
    assert_snapshot, example_request, fixture, make_symbolication_request, setup_service,
    symbol_server,
};

#[tokio::test]
async fn test_remove_bucket() {
    // Test with sources first, and then without. This test should verify that we do not leak
    // cached debug files to requests that no longer specify a source.

    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_symsrv, source) = symbol_server();

    let request = example_request(vec![source]);
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());

    let request = example_request(vec![]);
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());
}

#[tokio::test]
async fn test_add_bucket() {
    // Test without sources first, then with. This test should verify that we apply a new source
    // to requests immediately.

    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_symsrv, source) = symbol_server();

    let request = example_request(vec![]);
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());

    let request = example_request(vec![source]);
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());
}

#[tokio::test]
async fn test_apple_crash_report() {
    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_symsrv, source) = symbol_server();

    let report_file = std::fs::File::open(fixture("apple_crash_report.txt")).unwrap();

    let response = symbolication
        .process_apple_crash_report(
            None,
            Scope::Global,
            AttachmentFile::Local(report_file),
            Arc::new([source]),
            false,
            false,
        )
        .await;

    assert_snapshot!(response.unwrap());
}

#[tokio::test]
async fn test_wasm_payload() {
    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_symsrv, source) = symbol_server();

    let request = make_symbolication_request(
        vec![source],
        r#"[{
          "type":"wasm",
          "debug_id":"bda18fd8-5d4a-4eb8-9302-2d6bfad846b1",
          "code_id":"bda18fd85d4a4eb893022d6bfad846b1",
          "debug_file":"file://foo.invalid/demo.wasm"
        }]"#,
        r#"[{
          "frames":[{
            "instruction_addr":"0x8c",
            "addr_mode":"rel:0"
          }]
        }]"#,
    );
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());
}

/// Symbolicates a frame of the `12_c_minimum_with_inline` WASM module, served by a mock Sentry.
///
/// The module has no DWARF. The mock Sentry lists the module, and also its source map when
/// `with_map` is set.
async fn symbolicate_wasm_sourcemap_frame(with_map: bool) -> CompletedSymbolicationResponse {
    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_srv, source) = symbolicator_test::sentry_server(
        fixture("sourcemaps/12_c_minimum_with_inline"),
        move |_url, query| {
            if query.get("debug_id").map(String::as_str)
                != Some("3b5ea884-827c-57bd-af43-d4aee910713c")
            {
                return json!([]);
            }
            let mut files = vec![json!({ "id": "app.wasm", "symbolType": "wasm" })];
            if with_map {
                files.push(json!({ "id": "app.wasm.map", "symbolType": "wasmsourcemap" }));
            }
            json!(files)
        },
    );

    // 0x1d2 is the division of `divide`, inlined into `compute`, at `app.c` line 6.
    let request = make_symbolication_request(
        vec![SourceConfig::Sentry(Arc::new(source))],
        r#"[{
          "type":"wasm",
          "debug_id":"3b5ea884-827c-57bd-af43-d4aee910713c"
        }]"#,
        r#"[{
          "frames":[{
            "instruction_addr":"0x1d2",
            "addr_mode":"rel:0"
          }]
        }]"#,
    );
    symbolication.symbolicate(request).await.unwrap()
}

/// A WASM module without DWARF is symbolicated with the file and line from its source map.
#[tokio::test]
async fn test_wasm_sourcemap_payload() {
    let response = symbolicate_wasm_sourcemap_frame(true).await;
    insta::assert_yaml_snapshot!(response, @r#"
        stacktraces:
          - frames:
              - status: symbolicated
                original_index: 0
                addr_mode: "rel:0"
                instruction_addr: "0x1d2"
                symbol: ""
                sym_addr: "0x1a0"
                function: ""
                filename: app.c
                abs_path: "../app.c"
                lineno: 6
        modules:
          - debug_status: found
            features:
              has_debug_info: false
              has_unwind_info: false
              has_symbols: true
              has_sources: false
            arch: wasm32
            type: wasm
            debug_id: 3b5ea884-827c-57bd-af43-d4aee910713c
            image_addr: "0x0"
            candidates:
              - source: "sentry:project"
                location: "sentry://project_debug_file/app.wasm"
                download:
                  status: ok
                  features:
                    has_debug_info: false
                    has_unwind_info: false
                    has_symbols: true
                    has_sources: false
                debug:
                  status: ok
    "#);
}

/// Without its source map, the same frame has no file or line.
#[tokio::test]
async fn test_wasm_sourcemap_payload_without_map() {
    let response = symbolicate_wasm_sourcemap_frame(false).await;
    insta::assert_yaml_snapshot!(response, @r#"
        stacktraces:
          - frames:
              - status: missing_symbol
                original_index: 0
                addr_mode: "rel:0"
                instruction_addr: "0x1d2"
        modules:
          - debug_status: found
            features:
              has_debug_info: false
              has_unwind_info: false
              has_symbols: true
              has_sources: false
            arch: wasm32
            type: wasm
            debug_id: 3b5ea884-827c-57bd-af43-d4aee910713c
            image_addr: "0x0"
            candidates:
              - source: "sentry:project"
                location: "sentry://project_debug_file/app.wasm"
                download:
                  status: ok
                  features:
                    has_debug_info: false
                    has_unwind_info: false
                    has_symbols: true
                    has_sources: false
                debug:
                  status: ok
    "#);
}

#[tokio::test]
async fn test_source_candidates() {
    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_symsrv, source) = symbol_server();

    // its not wasm, but that is the easiest to write tests because of relative
    // addressing ;-)
    let request = make_symbolication_request(
        vec![source],
        r#"[{
          "type":"wasm",
          "debug_id":"7f883fcd-c553-36d0-a809-b0150f09500b",
          "code_id":"7f883fcdc55336d0a809b0150f09500b"
        }]"#,
        r#"[{
          "frames":[{
            "instruction_addr":"0x3880",
            "addr_mode":"rel:0"
          }]
        }]"#,
    );
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());
}

#[tokio::test]
async fn test_dotnet_integration() {
    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_srv, source) = symbol_server();

    let request = make_symbolication_request(
        vec![source],
        r#"[{
          "type":"pe_dotnet",
          "debug_file":"integration.pdb",
          "debug_id":"0c1033f78632492e91c6c314b72e1920e60b819d"
        }]"#,
        r#"[{
          "frames":[{
            "instruction_addr": 10,
            "function_id": 6,
            "addr_mode":"rel:0"
          }, {
            "instruction_addr": 6,
            "function_id": 5,
            "addr_mode": "rel:0"
          }, {
            "instruction_addr": 0,
            "function_id": 3,
            "addr_mode": "rel:0"
          }, {
            "instruction_addr": 0,
            "function_id": 2,
            "addr_mode": "rel:0"
          }, {
            "instruction_addr": 45,
            "function_id": 1,
            "addr_mode": "rel:0"
          }]
        }]"#,
    );
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());
}

#[tokio::test]
async fn test_dotnet_windows_pdb() {
    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_srv, source) = symbol_server();

    // try to symbolicate a `PE_DOTNET` event with a Windows PDB file, this should fail
    let request = make_symbolication_request(
        vec![source],
        r#"[{
          "type":"pe_dotnet",
          "debug_file":"crash.pdb",
          "debug_id":"3249d99d0c4049318610f4e4fb0b6936"
        }]"#,
        r#"[{
          "frames":[{
            "instruction_addr": 10,
            "function_id": 6,
            "addr_mode":"rel:0"
          }, {
            "instruction_addr": 6,
            "function_id": 5,
            "addr_mode": "rel:0"
          }, {
            "instruction_addr": 0,
            "function_id": 3,
            "addr_mode": "rel:0"
          }, {
            "instruction_addr": 0,
            "function_id": 2,
            "addr_mode": "rel:0"
          }, {
            "instruction_addr": 45,
            "function_id": 1,
            "addr_mode": "rel:0"
          }]
        }]"#,
    );
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());
}

#[tokio::test]
async fn test_dotnet_embedded_sources() {
    let (symbolication, _cache_dir) = setup_service(|_| ());
    let (_srv, source) = symbol_server();

    let request = make_symbolication_request(
        vec![source],
        r#"[{
          "type":"pe_dotnet",
          "debug_file":"portable-embedded.pdb",
          "debug_id":"b6919861-510c-4887-9994-943f64f70c37-870b9ef9"
        }]"#,
        r#"[{
          "frames":[{
            "instruction_addr": 47,
            "function_id": 5,
            "addr_mode":"rel:0"
          }]
        }]"#,
    );
    let response = symbolication.symbolicate(request).await;

    assert_snapshot!(response.unwrap());
}
