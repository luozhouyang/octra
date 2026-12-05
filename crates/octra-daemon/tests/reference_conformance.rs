//! Conformance assertions for the boundaries recorded in
//! `.livingdocs/architecture/reference-models.md`.
//!
//! This suite asserts the parts of the matrix that are directly observable in
//! code. Product exclusions that are not runtime behavior remain
//! documentation-only assertions in the reference view.

use octra_api_plugin_runtime::PluginRegistry;
use octra_api_plugin_types::{API_PLUGIN_API_VERSION, PluginPhase};
use octra_daemon::llm_upstream::LLM_ROUTE_PATHS;
use octra_llm_plugin_types::LLM_PLUGIN_API_VERSION;
use octra_mcp_core::protocol::{
    LATEST_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS, is_supported, is_valid_server_name,
    parse_tool_name, qualify_tool_name,
};
use octra_mcp_gateway::conversion::parse_openapi;
use serde_json::json;

#[test]
fn mcp_protocol_window_matches_the_reference_view() {
    assert_eq!(
        SUPPORTED_PROTOCOL_VERSIONS,
        ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"]
    );
    assert_eq!(LATEST_PROTOCOL_VERSION, "2025-11-25");
    assert!(is_supported("2025-11-25"));
    assert!(!is_supported("2026-07-28"));
}

#[test]
fn mcp_tool_namespace_rules_are_stable() {
    assert_eq!(qualify_tool_name("github", "search"), "github__search");
    assert_eq!(
        parse_tool_name("github__search"),
        Some(("github", "search"))
    );
    assert_eq!(parse_tool_name("github__search__extra"), None);
    assert_eq!(parse_tool_name("__search"), None);
    assert!(is_valid_server_name("github"));
    assert!(!is_valid_server_name("github__search"));
    assert!(!is_valid_server_name("bad name"));
}

#[test]
fn openapi_conversion_rejects_external_refs_without_a_location() {
    let document = json!({
        "openapi": "3.0.3",
        "info": {"title": "External", "version": "1"},
        "servers": [{"url": "https://api.example.test"}],
        "paths": {"/pets": {"$ref": "./paths.yaml#/pets"}}
    });

    let error = parse_openapi(&document.to_string()).unwrap_err();
    assert!(
        error.contains("requires document_url or document_base_dir"),
        "{error}"
    );
}

#[test]
fn openapi_conversion_rejects_unsupported_request_body_media_types() {
    let document = json!({
        "openapi": "3.0.3",
        "info": {"title": "Bodies", "version": "1"},
        "servers": [{"url": "https://api.example.test"}],
        "paths": {
            "/bodies": {
                "post": {
                    "operationId": "bodies",
                    "requestBody": {
                        "content": {"application/xml": {"schema": {"type": "object"}}}
                    },
                    "responses": {"200": {"description": "ok"}}
                }
            }
        }
    });

    let error = parse_openapi(&document.to_string()).unwrap_err();
    assert!(
        error.contains("unsupported OpenAPI request body media types"),
        "{error}"
    );
}

#[test]
fn plugin_contract_versions_match_the_reference_view() {
    assert_eq!(API_PLUGIN_API_VERSION, "3");
    assert_eq!(LLM_PLUGIN_API_VERSION, 7);
}

#[test]
fn api_builtin_manifests_only_declare_kong_phases() {
    let mut registry = PluginRegistry::new();
    octra_api_plugin_builtin::register(&mut registry);

    let api_phases = [
        PluginPhase::Certificate,
        PluginPhase::Rewrite,
        PluginPhase::Access,
        PluginPhase::Response,
        PluginPhase::HeaderFilter,
        PluginPhase::BodyFilter,
        PluginPhase::Log,
    ];

    for manifest in registry.manifests() {
        for phase in &manifest.phases {
            assert!(
                api_phases.contains(phase),
                "{} declares a non-API phase {phase:?}",
                manifest.name
            );
        }
    }
}

#[test]
fn llm_routes_are_exact_and_do_not_include_broad_prefixes() {
    assert_eq!(
        LLM_ROUTE_PATHS,
        [
            "/v1/chat/completions",
            "/v1/responses",
            "/v1/messages",
            "/v1/messages/count_tokens",
            "/v1/models",
            "/v1beta/models",
            "/v1beta/models/{model}:{action}",
        ]
    );
    assert!(!LLM_ROUTE_PATHS.contains(&"/v1"));
    assert!(!LLM_ROUTE_PATHS.contains(&"/v1beta"));
}
