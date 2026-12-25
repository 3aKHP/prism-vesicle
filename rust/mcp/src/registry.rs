use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value};
use vesicle_config::ConfigView;
use vesicle_permissions::PermissionMode;

use crate::{
    config::{McpConfigLoadResult, load_mcp_config},
    connection::{McpConnection, McpConnectionInfo},
    permissions::{McpPermissionApprover, McpPermissionDecision, authorize_mcp_call},
    result_delivery::{
        McpCallOutputPersistence, McpResultDeliveryContext, deliver_mcp_tool_result,
    },
    types::{
        McpCancellation, McpConfig, McpError, McpFailureKind, McpProtocolEra, McpRawTool,
        McpServerConfig, McpServerStatus, McpToolBinding, McpToolCall, McpToolDefinition,
        McpToolEvent, McpToolResult, McpTransport, build_mcp_tool_alias, mcp_tool_filter_matches,
        schema_from_mcp_tool, tool_definition_from_mcp_binding,
    },
};

#[derive(Clone, Debug, Default)]
pub struct McpOutputPersistenceOptions {
    pub session_id: String,
    pub auto_truncate: bool,
}

#[derive(Clone, Debug, Default)]
pub struct McpRegistryOptions {
    pub cancel: Option<McpCancellation>,
    pub output_persistence: Option<McpOutputPersistenceOptions>,
}

#[derive(Clone)]
pub struct McpExecutionContext {
    pub root_dir: PathBuf,
    pub vision_enabled: bool,
    pub permission_mode: PermissionMode,
    pub session_id: String,
    pub permission_approver: Option<Arc<dyn McpPermissionApprover>>,
    pub cancel: Option<McpCancellation>,
    pub output_persistence: Option<McpOutputPersistenceOptions>,
}

impl McpExecutionContext {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            vision_enabled: false,
            permission_mode: PermissionMode::Momentum,
            session_id: "default".to_owned(),
            permission_approver: None,
            cancel: None,
            output_persistence: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpInspection {
    pub configured: bool,
    pub path: String,
    pub env_path: String,
    pub has_env_file: bool,
    pub enabled: bool,
    pub statuses: Vec<McpServerStatus>,
}

pub struct McpRegistry {
    connections: BTreeMap<String, McpConnection>,
    bindings: IndexMap<String, McpToolBinding>,
    statuses: Vec<McpServerStatus>,
    output_persistence: Option<McpOutputPersistenceOptions>,
}

impl McpRegistry {
    pub fn empty() -> Self {
        Self {
            connections: BTreeMap::new(),
            bindings: IndexMap::new(),
            statuses: Vec::new(),
            output_persistence: None,
        }
    }

    pub async fn from_config(
        config: &McpConfig,
        engine: Option<&str>,
        options: McpRegistryOptions,
    ) -> Result<Self, McpError> {
        if !config.enabled {
            let statuses = config
                .servers
                .iter()
                .map(|server| {
                    disconnected_status(
                        server,
                        server.enabled,
                        if server.enabled {
                            "global MCP disabled".to_owned()
                        } else {
                            "server disabled".to_owned()
                        },
                    )
                })
                .collect();
            return Ok(Self {
                connections: BTreeMap::new(),
                bindings: IndexMap::new(),
                statuses,
                output_persistence: options.output_persistence,
            });
        }

        let mut connections: BTreeMap<String, McpConnection> = BTreeMap::new();
        let mut bindings: IndexMap<String, McpToolBinding> = IndexMap::new();
        let mut statuses: Vec<McpServerStatus> = Vec::new();

        for server in &config.servers {
            if options
                .cancel
                .as_ref()
                .is_some_and(McpCancellation::is_cancelled)
            {
                close_all(&connections).await;
                return Err(McpError::cancelled());
            }
            if !server.enabled {
                statuses.push(disconnected_status(
                    server,
                    false,
                    "server disabled".to_owned(),
                ));
                continue;
            }
            if let Some(engine_id) = engine
                && !server.enabled_engines.is_empty()
                && !server.enabled_engines.iter().any(|e| e == engine_id)
            {
                statuses.push(disconnected_status(
                    server,
                    false,
                    format!("not enabled for {engine_id}"),
                ));
                continue;
            }

            let connection =
                match McpConnection::connect(server.clone(), options.cancel.as_ref()).await {
                    Ok(conn) => conn,
                    Err(error) if error.cancelled => {
                        close_all(&connections).await;
                        return Err(error);
                    }
                    Err(error) => {
                        statuses.push(McpServerStatus {
                            id: server.id.clone(),
                            transport: server.transport,
                            enabled: true,
                            connected: false,
                            tool_count: 0,
                            negotiation: Some(server.negotiation),
                            era: Some(McpProtocolEra::Unknown),
                            protocol_version: None,
                            failure_kind: error.failure_kind.or(Some(McpFailureKind::Transport)),
                            error: Some(error.message),
                            detail: None,
                        });
                        continue;
                    }
                };

            let conn_info = connection.info().await;
            match connection.list_tools(options.cancel.as_ref()).await {
                Ok(raw_tools) => {
                    let server_bindings = build_bindings(server, &raw_tools);
                    if let Some(dup) = server_bindings
                        .iter()
                        .find(|b| bindings.contains_key(&b.alias))
                    {
                        let _ = connection.close().await;
                        statuses.push(McpServerStatus {
                            id: server.id.clone(),
                            transport: server.transport,
                            enabled: true,
                            connected: false,
                            tool_count: 0,
                            negotiation: Some(server.negotiation),
                            era: Some(conn_info.era),
                            protocol_version: Some(conn_info.protocol_version),
                            failure_kind: Some(McpFailureKind::Protocol),
                            error: Some(format!("duplicate MCP tool alias \"{}\"", dup.alias)),
                            detail: None,
                        });
                        continue;
                    }

                    let tool_count = server_bindings.len();
                    for binding in server_bindings {
                        bindings.insert(binding.alias.clone(), binding);
                    }
                    connections.insert(server.id.clone(), connection);
                    statuses.push(McpServerStatus {
                        id: server.id.clone(),
                        transport: server.transport,
                        enabled: true,
                        connected: true,
                        tool_count,
                        negotiation: Some(conn_info.negotiation),
                        era: Some(conn_info.era),
                        protocol_version: Some(conn_info.protocol_version.clone()),
                        failure_kind: None,
                        error: None,
                        detail: Some(describe_connection(server, &conn_info)),
                    });
                }
                Err(error) => {
                    let _ = connection.close().await;
                    if error.cancelled
                        || options
                            .cancel
                            .as_ref()
                            .is_some_and(McpCancellation::is_cancelled)
                    {
                        close_all(&connections).await;
                        return Err(McpError::cancelled());
                    }
                    let fallback_kind = if conn_info.era == McpProtocolEra::Modern {
                        McpFailureKind::Protocol
                    } else {
                        McpFailureKind::LegacyHandshake
                    };
                    statuses.push(McpServerStatus {
                        id: server.id.clone(),
                        transport: server.transport,
                        enabled: true,
                        connected: false,
                        tool_count: 0,
                        negotiation: Some(server.negotiation),
                        era: Some(conn_info.era),
                        protocol_version: Some(conn_info.protocol_version),
                        failure_kind: error.failure_kind.or(Some(fallback_kind)),
                        error: Some(error.message),
                        detail: None,
                    });
                }
            }
        }

        Ok(Self {
            connections,
            bindings,
            statuses,
            output_persistence: options.output_persistence,
        })
    }

    pub fn definitions(&self) -> Vec<McpToolDefinition> {
        self.bindings
            .values()
            .map(tool_definition_from_mcp_binding)
            .collect()
    }

    pub fn bindings(&self) -> Vec<&McpToolBinding> {
        self.bindings.values().collect()
    }

    pub fn binding(&self, alias: &str) -> Option<&McpToolBinding> {
        self.bindings.get(alias)
    }

    pub fn statuses(&self) -> &[McpServerStatus] {
        &self.statuses
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.bindings.contains_key(name)
    }

    pub async fn execute(
        &self,
        call: &McpToolCall,
        context: &McpExecutionContext,
    ) -> Result<McpToolResult, McpError> {
        if context
            .cancel
            .as_ref()
            .is_some_and(McpCancellation::is_cancelled)
        {
            return Err(McpError::cancelled());
        }

        let Some(binding) = self.bindings.get(&call.name) else {
            return Ok(McpToolResult {
                call_id: call.id.clone(),
                name: call.name.clone(),
                ok: false,
                content: format!("Unknown MCP tool: {}", call.name),
                images: None,
                mcp_event: None,
            });
        };

        let Some(connection) = self.connections.get(&binding.server_id) else {
            return Ok(McpToolResult {
                call_id: call.id.clone(),
                name: call.name.clone(),
                ok: false,
                content: format!("MCP server is not connected: {}", binding.server_id),
                images: None,
                mcp_event: Some(event_from_binding(binding, true, None)),
            });
        };

        let args = match parse_tool_arguments(&call.arguments) {
            Ok(args) => args,
            Err(error) => {
                return Ok(McpToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    ok: false,
                    content: error,
                    images: None,
                    mcp_event: Some(event_from_binding(binding, true, None)),
                });
            }
        };

        // Enforce Tool Permission Runtime (`vesicle-permissions`) BEFORE
        // sending any RPC over the wire. Every MCP tool is classified as
        // `mutate` regardless of remote names or hints.
        let decision = authorize_mcp_call(
            &context.session_id,
            &call.id,
            &binding.alias,
            &call.arguments,
            context.permission_mode,
            context.permission_approver.as_deref(),
        );
        match decision {
            Ok(McpPermissionDecision::Allowed) => {}
            Ok(McpPermissionDecision::Denied { reason }) => {
                return Ok(McpToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    ok: false,
                    content: reason,
                    images: None,
                    mcp_event: Some(event_from_binding(binding, true, None)),
                });
            }
            Err(error) => {
                return Ok(McpToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    ok: false,
                    content: error,
                    images: None,
                    mcp_event: Some(event_from_binding(binding, true, None)),
                });
            }
        }

        let call_result = match connection
            .call_tool(&binding.tool_name, args, context.cancel.as_ref())
            .await
        {
            Ok(result) => result,
            Err(error) if error.cancelled => return Err(error),
            Err(error) => {
                return Ok(McpToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    ok: false,
                    content: error.message,
                    images: None,
                    mcp_event: Some(event_from_binding(binding, true, None)),
                });
            }
        };

        let effective_persistence = context
            .output_persistence
            .as_ref()
            .or(self.output_persistence.as_ref());
        let delivery_ctx = McpResultDeliveryContext {
            root_dir: context.root_dir.clone(),
            vision_enabled: context.vision_enabled,
            server_id: binding.server_id.clone(),
            tool_name: binding.tool_name.clone(),
            cancel: context.cancel.clone(),
            output_persistence: effective_persistence.map(|cfg| McpCallOutputPersistence {
                session_id: cfg.session_id.clone(),
                tool_call_id: call.id.clone(),
                arguments: call.arguments.clone(),
                auto_truncate: cfg.auto_truncate,
            }),
        };

        let delivered = deliver_mcp_tool_result(&call_result, &delivery_ctx).await?;
        let summary = EventSummary {
            image_count: delivered.image_count,
            omitted_content_count: delivered.omitted_content_count,
            has_structured_content: call_result.structured_content.is_some(),
        };

        Ok(McpToolResult {
            call_id: call.id.clone(),
            name: call.name.clone(),
            ok: !call_result.is_error,
            content: delivered.content,
            images: delivered.images,
            mcp_event: Some(event_from_binding(
                binding,
                call_result.is_error,
                Some(summary),
            )),
        })
    }

    pub async fn close(&self) {
        close_all(&self.connections).await;
    }
}

pub async fn create_mcp_registry_for_engine(
    engine: &str,
    options: McpRegistryOptions,
) -> Result<McpRegistry, McpError> {
    let loaded = match load_mcp_config() {
        Ok(loaded) => loaded,
        Err(_) => return Ok(McpRegistry::empty()),
    };
    match loaded {
        McpConfigLoadResult::Unconfigured { .. } => Ok(McpRegistry::empty()),
        McpConfigLoadResult::Configured { config, .. } => {
            if !config.enabled {
                return Ok(McpRegistry::empty());
            }
            McpRegistry::from_config(&config, Some(engine), options).await
        }
    }
}

pub async fn inspect_mcp_config(options: McpRegistryOptions) -> Result<McpInspection, McpError> {
    let loaded = match load_mcp_config() {
        Ok(loaded) => loaded,
        Err(error) => {
            return Ok(McpInspection {
                configured: true,
                path: ConfigView::Mcp.path().unwrap_or_default(),
                env_path: ConfigView::Env.path().unwrap_or_default(),
                has_env_file: false,
                enabled: false,
                statuses: vec![McpServerStatus {
                    id: "config".to_owned(),
                    transport: McpTransport::StreamableHttp,
                    enabled: true,
                    connected: false,
                    tool_count: 0,
                    negotiation: None,
                    era: None,
                    protocol_version: None,
                    failure_kind: Some(McpFailureKind::Config),
                    error: Some(error.message),
                    detail: None,
                }],
            });
        }
    };

    match loaded {
        McpConfigLoadResult::Unconfigured {
            path,
            env_path,
            has_env_file,
        } => Ok(McpInspection {
            configured: false,
            path,
            env_path,
            has_env_file,
            enabled: false,
            statuses: Vec::new(),
        }),
        McpConfigLoadResult::Configured {
            config,
            env_path,
            has_env_file,
        } => {
            let enabled = config.enabled;
            let path = config.path.clone();
            let registry = McpRegistry::from_config(&config, None, options).await?;
            let statuses = registry.statuses().to_vec();
            registry.close().await;
            Ok(McpInspection {
                configured: true,
                path,
                env_path,
                has_env_file,
                enabled,
                statuses,
            })
        }
    }
}

async fn close_all(connections: &BTreeMap<String, McpConnection>) {
    for connection in connections.values() {
        let _ = connection.close().await;
    }
}

fn build_bindings(server: &McpServerConfig, tools: &[McpRawTool]) -> Vec<McpToolBinding> {
    let include = normalize_tool_filter(&server.include_tools);
    let exclude = normalize_tool_filter(&server.exclude_tools);
    let mut bindings = Vec::new();
    for raw_tool in tools {
        let tool_name = raw_tool.name.trim();
        if tool_name.is_empty() {
            continue;
        }
        let description = raw_tool
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("MCP tool {tool_name} from {}", server.id));
        let binding = McpToolBinding {
            alias: build_mcp_tool_alias(&server.id, tool_name, server.tool_prefix.as_deref()),
            server_id: server.id.clone(),
            tool_name: tool_name.to_owned(),
            description,
            input_schema: schema_from_mcp_tool(raw_tool),
        };
        if !include.is_empty() && !mcp_tool_filter_matches(&include, &binding) {
            continue;
        }
        if !exclude.is_empty() && mcp_tool_filter_matches(&exclude, &binding) {
            continue;
        }
        bindings.push(binding);
    }
    bindings
}

fn normalize_tool_filter(values: &[String]) -> HashSet<String> {
    values
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_tool_arguments(source: &str) -> Result<Map<String, Value>, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|error| format!("Invalid MCP tool arguments: {error}"))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err("MCP tool arguments must be a JSON object.".to_owned()),
    }
}

fn describe_connection(server: &McpServerConfig, info: &McpConnectionInfo) -> String {
    if let Some(obj) = info.server_info.as_ref().and_then(Value::as_object) {
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !name.is_empty() && !version.is_empty() {
            return format!("{name} {version}");
        }
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    server.url.clone()
}

fn disconnected_status(server: &McpServerConfig, enabled: bool, detail: String) -> McpServerStatus {
    McpServerStatus {
        id: server.id.clone(),
        transport: server.transport,
        enabled,
        connected: false,
        tool_count: 0,
        negotiation: Some(server.negotiation),
        era: None,
        protocol_version: None,
        failure_kind: None,
        error: None,
        detail: Some(detail),
    }
}

struct EventSummary {
    image_count: usize,
    omitted_content_count: usize,
    has_structured_content: bool,
}

fn event_from_binding(
    binding: &McpToolBinding,
    is_error: bool,
    summary: Option<EventSummary>,
) -> McpToolEvent {
    let (image_count, omitted_content_count, has_structured_content) = match summary {
        Some(s) => (
            (s.image_count > 0).then_some(s.image_count),
            (s.omitted_content_count > 0).then_some(s.omitted_content_count),
            s.has_structured_content.then_some(true),
        ),
        None => (None, None, None),
    };
    McpToolEvent {
        kind: "mcp_tool".to_owned(),
        server_id: binding.server_id.clone(),
        alias: binding.alias.clone(),
        tool_name: binding.tool_name.clone(),
        is_error,
        image_count,
        omitted_content_count,
        has_structured_content,
    }
}
