//! Dual-era Streamable HTTP MCP Client runtime for Prism Vesicle.
//!
//! Wraps the official `rmcp` SDK behind a narrow, host-neutral facade. SDK
//! types never enter callers (`core`, providers, permissions, CLI, or TUI).

mod config;
mod connection;
mod output_persistence;
mod permissions;
mod registry;
mod result_delivery;
mod transport;
mod types;

pub use config::{
    McpConfigLoadResult, RedactedMcpServerSummary, add_mcp_server, from_config_registry,
    from_config_server, load_mcp_config, parse_mcp_config, redact_headers, remove_mcp_server,
    validate_host_config,
};
pub use connection::{McpConnection, McpConnectionInfo};
pub use output_persistence::{
    MCP_INLINE_PREVIEW_BYTES, MCP_INLINE_TRUNCATE_THRESHOLD_BYTES, McpOutputPersistenceTarget,
    PersistableMcpImage, PersistedMcpOutput, compose_mcp_output_persistence_hint,
    compose_truncated_mcp_preview, mcp_output_session_dir, persist_mcp_output,
    should_truncate_mcp_output,
};
pub use permissions::{
    McpPermissionApprover, McpPermissionDecision, authorize_mcp_call, mcp_permission_class,
};
pub use registry::{
    McpExecutionContext, McpInspection, McpOutputPersistenceOptions, McpRegistry,
    McpRegistryOptions, create_mcp_registry_for_engine, inspect_mcp_config,
};
pub use result_delivery::{
    DeliveredMcpToolResult, McpCallOutputPersistence, McpResultDeliveryContext,
    deliver_mcp_tool_result,
};
pub use types::{
    DEFAULT_LEGACY_PROTOCOL_VERSION, DEFAULT_TIMEOUT_SECONDS, McpCancellation, McpConfig,
    McpDeferredContentCandidate, McpError, McpFailureKind, McpInlineImageCandidate,
    McpNegotiationMode, McpProtocolEra, McpRawTool, McpResultDiagnostic, McpResultDiagnosticCode,
    McpServerConfig, McpServerStatus, McpToolBinding, McpToolCall, McpToolCallResult,
    McpToolDefinition, McpToolEvent, McpToolFunction, McpToolResult, McpTransport,
    SUPPORTED_MODERN_PROTOCOL_VERSIONS, build_mcp_tool_alias, mcp_tool_filter_matches,
    normalize_mcp_tool_result, normalize_tool_call_result, redact_message, sanitize_tool_name,
    schema_from_mcp_tool, tool_definition_from_mcp_binding,
};
