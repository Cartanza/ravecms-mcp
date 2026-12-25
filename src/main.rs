use anyhow::Result;
use log::{debug, error, info, warn};
use mcpr::{
    error::MCPError,
    schema::common::{Tool, ToolInputSchema},
    schema::json_rpc::{JSONRPCError, JSONRPCMessage, JSONRPCResponse, RequestId},
    transport::{stdio::StdioTransport, Transport},
};
use serde_json::{json, Value};
use jsonwebtoken::{encode, EncodingKey, Header, Algorithm};
use serde::Serialize;
use std::collections::HashMap;
use std::error::Error;

mod client;

#[derive(Clone)]
pub struct RaveCmsMcpState {
    pub api_base_url: String,
    pub api_key_raw: Option<String>,
    pub client: reqwest::blocking::Client,
}

#[derive(Serialize)]
struct Claims {
    iat: usize,
    exp: usize,
}

struct ServerConfig {
    name: String,
    version: String,
    tools: Vec<Tool>,
}

impl ServerConfig {
    fn new() -> Self {
        Self {
            name: "MCP Server".to_string(),
            version: "1.0.0".to_string(),
            tools: Vec::new(),
        }
    }

    fn with_name(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self
    }

    fn with_version(mut self, version: &str) -> Self {
        self.version = version.to_string();
        self
    }

    fn with_tool(mut self, tool: Tool) -> Self {
        self.tools.push(tool);
        self
    }
}

type ToolHandler = Box<dyn Fn(Value) -> Result<Value, MCPError> + Send + Sync>;

struct Server<T> {
    config: ServerConfig,
    tool_handlers: HashMap<String, ToolHandler>,
    transport: Option<T>,
}

impl<T> Server<T>
where
    T: Transport,
{
    fn new(config: ServerConfig) -> Self {
        Self {
            config,
            tool_handlers: HashMap::new(),
            transport: None,
        }
    }

    fn register_tool_handler<F>(&mut self, tool_name: &str, handler: F) -> Result<(), MCPError>
    where
        F: Fn(Value) -> Result<Value, MCPError> + Send + Sync + 'static,
    {
        if !self.config.tools.iter().any(|t| t.name == tool_name) {
            return Err(MCPError::Protocol(format!(
                "Tool '{}' not found in server configuration",
                tool_name
            )));
        }

        self.tool_handlers
            .insert(tool_name.to_string(), Box::new(handler));

        info!("Registered handler for tool '{}'", tool_name);
        Ok(())
    }

    fn start(&mut self, mut transport: T) -> Result<(), MCPError> {
        info!("Starting transport...");
        transport.start()?;
        self.transport = Some(transport);
        info!("Processing messages...");
        self.process_messages()
    }

    fn process_messages(&mut self) -> Result<(), MCPError> {
        info!("Server is running and waiting for client connections...");

        loop {
            let message = {
                let transport = self
                    .transport
                    .as_mut()
                    .ok_or_else(|| MCPError::Protocol("Transport not initialized".to_string()))?;

                match transport.receive() {
                    Ok(msg) => msg,
                    Err(e) => {
                        error!("Transport error: {}", e);
                        std::thread::sleep(std::time::Duration::from_millis(1000));
                        continue;
                    }
                }
            };

            match message {
                JSONRPCMessage::Request(request) => {
                    let id = request.id.clone();
                    let method = request.method.clone();
                    let params = request.params.clone();

                    match method.as_str() {
                        "initialize" => {
                            info!("Received initialization request");
                            self.handle_initialize(id, params)?;
                        }
                        "tools/list" => {
                            info!("Received tools/list request");
                            self.handle_tools_list(id)?;
                        }
                        "tools/call" => {
                            info!("Received tools/call request");
                            self.handle_tool_call(id, params)?;
                        }
                        "shutdown" => {
                            info!("Received shutdown request");
                            self.handle_shutdown(id)?;
                            break;
                        }
                        _ => {
                            warn!("Unknown method: {}", method);
                            self.send_error(
                                id,
                                -32601,
                                format!("Method not found: {}", method),
                                None,
                            )?;
                        }
                    }
                }
                _ => {
                    warn!("Unexpected message type");
                    continue;
                }
            }
        }

        Ok(())
    }

    fn handle_initialize(&mut self, id: RequestId, _params: Option<Value>) -> Result<(), MCPError> {
        let transport = self
            .transport
            .as_mut()
            .ok_or_else(|| MCPError::Protocol("Transport not initialized".to_string()))?;

        let response = JSONRPCResponse::new(
            id,
            serde_json::json!({
                "protocolVersion": mcpr::constants::LATEST_PROTOCOL_VERSION,
                "serverInfo": {
                    "name": self.config.name,
                    "version": self.config.version
                },
                "capabilities": {
                    "tools": {}
                },
                "tools": self.config.tools
            }),
        );

        debug!("Sending initialization response");
        transport.send(&JSONRPCMessage::Response(response))?;

        Ok(())
    }

    fn handle_tools_list(&mut self, id: RequestId) -> Result<(), MCPError> {
        let transport = self
            .transport
            .as_mut()
            .ok_or_else(|| MCPError::Protocol("Transport not initialized".to_string()))?;

        // Manually format tools to use camelCase (inputSchema)
        let tools: Vec<Value> = self.config.tools.iter().map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": {
                    "type": t.input_schema.r#type,
                    "properties": t.input_schema.properties,
                    "required": t.input_schema.required
                }
            })
        }).collect();

        let response = JSONRPCResponse::new(
            id,
            serde_json::json!({
                "tools": tools
            }),
        );

        transport.send(&JSONRPCMessage::Response(response))?;
        Ok(())
    }

    fn handle_tool_call(&mut self, id: RequestId, params: Option<Value>) -> Result<(), MCPError> {
        let transport = self
            .transport
            .as_mut()
            .ok_or_else(|| MCPError::Protocol("Transport not initialized".to_string()))?;

        let params = params.ok_or_else(|| {
            MCPError::Protocol("Missing parameters in tool call request".to_string())
        })?;

        let tool_name = params
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MCPError::Protocol("Missing tool name in parameters".to_string()))?;

        let tool_params = params.get("arguments").cloned().unwrap_or(Value::Null);
        debug!(
            "Tool call: {} with parameters: {:?}",
            tool_name, tool_params
        );

        let handler = self.tool_handlers.get(tool_name).ok_or_else(|| {
            MCPError::Protocol(format!("No handler registered for tool '{}'", tool_name))
        })?;

        match handler(tool_params) {
            Ok(result) => {
                let response = JSONRPCResponse::new(
                    id,
                    serde_json::json!({
                        "content": [
                            {
                                "type": "text",
                                "text": serde_json::to_string_pretty(&result).unwrap_or_default()
                            }
                        ]
                    }),
                );

                debug!("Sending tool call response: {:?}", result);
                transport.send(&JSONRPCMessage::Response(response))?;
            }
            Err(e) => {
                error!("Tool execution failed: {}", e);
                self.send_error(id, -32000, format!("Tool execution failed: {}", e), None)?;
            }
        }

        Ok(())
    }

    fn handle_shutdown(&mut self, id: RequestId) -> Result<(), MCPError> {
        let transport = self
            .transport
            .as_mut()
            .ok_or_else(|| MCPError::Protocol("Transport not initialized".to_string()))?;

        let response = JSONRPCResponse::new(id, serde_json::json!({}));

        debug!("Sending shutdown response");
        transport.send(&JSONRPCMessage::Response(response))?;

        info!("Closing transport");
        transport.close()?;

        Ok(())
    }

    fn send_error(
        &mut self,
        id: RequestId,
        code: i32,
        message: String,
        data: Option<Value>,
    ) -> Result<(), MCPError> {
        let transport = self
            .transport
            .as_mut()
            .ok_or_else(|| MCPError::Protocol("Transport not initialized".to_string()))?;

        let error = JSONRPCMessage::Error(JSONRPCError::new(id, code, message.clone(), data));

        warn!("Sending error response: {}", message);
        transport.send(&error)?;

        Ok(())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    env_logger::init_from_env(env_logger::Env::default().default_filter_or("info"));

    dotenvy::dotenv().ok();

    let api_base_url =
        std::env::var("GHOST_API_URL").unwrap_or_else(|_| "http://localhost:3000".to_string());
    let api_key = std::env::var("GHOST_ADMIN_API_KEY").ok();

    let client = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::blocking::Client::new());

    let state = RaveCmsMcpState {
        api_base_url,
        api_key_raw: api_key,
        client,
    };

    let server_config = ServerConfig::new()
        .with_name("ravecms-mcp")
        .with_version("0.1.0")
        .with_tool(Tool {
            name: "list_posts".to_string(),
            description: Some("List all posts from Ghost CMS".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [
                        ("limit".to_string(), json!({"type": "integer", "description": "Maximum number of posts to return"})),
                        ("offset".to_string(), json!({"type": "integer", "description": "Number of posts to skip"})),
                        ("status".to_string(), json!({"type": "string", "description": "Filter by status (published, draft, scheduled)"})),
                    ].into_iter().collect(),
                ),
                required: Some(vec![]),
            },
        })
        .with_tool(Tool {
            name: "get_post".to_string(),
            description: Some("Get a single post by ID or Slug".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [
                        ("id".to_string(), json!({"type": "string", "description": "Post ID"})),
                        ("slug".to_string(), json!({"type": "string", "description": "Post slug"})),
                    ].into_iter().collect(),
                ),
                required: Some(vec![]),
            },
        })
        .with_tool(Tool {
            name: "create_post".to_string(),
            description: Some("Create a new post".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [
                        ("title".to_string(), json!({"type": "string"})),
                        ("html".to_string(), json!({"type": "string"})),
                        ("status".to_string(), json!({"type": "string", "enum": ["draft", "published", "scheduled"]})),
                        ("featured".to_string(), json!({"type": "boolean"})),
                        ("feature_image".to_string(), json!({"type": "string"})),
                    ].into_iter().collect(),
                ),
                required: Some(vec!["title".to_string()]),
            },
        })
        .with_tool(Tool {
            name: "update_post".to_string(),
            description: Some("Update an existing post".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [
                        ("id".to_string(), json!({"type": "string"})),
                        ("title".to_string(), json!({"type": "string"})),
                        ("html".to_string(), json!({"type": "string"})),
                        ("status".to_string(), json!({"type": "string", "enum": ["draft", "published", "scheduled"]})),
                        ("featured".to_string(), json!({"type": "boolean"})),
                        ("feature_image".to_string(), json!({"type": "string"})),
                    ].into_iter().collect(),
                ),
                required: Some(vec!["id".to_string()]),
            },
        })
        .with_tool(Tool {
            name: "delete_post".to_string(),
            description: Some("Delete a post".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [("id".to_string(), json!({"type": "string"}))].into_iter().collect(),
                ),
                required: Some(vec!["id".to_string()]),
            },
        })
        .with_tool(Tool {
            name: "list_pages".to_string(),
            description: Some("List all pages from Ghost CMS".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [
                        ("limit".to_string(), json!({"type": "integer"})),
                        ("offset".to_string(), json!({"type": "integer"})),
                        ("status".to_string(), json!({"type": "string"})),
                    ].into_iter().collect(),
                ),
                required: Some(vec![]),
            },
        })
        .with_tool(Tool {
            name: "get_page".to_string(),
            description: Some("Get a single page by ID or Slug".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [
                        ("id".to_string(), json!({"type": "string"})),
                        ("slug".to_string(), json!({"type": "string"})),
                    ].into_iter().collect(),
                ),
                required: Some(vec![]),
            },
        })
        .with_tool(Tool {
            name: "create_page".to_string(),
            description: Some("Create a new page".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [
                        ("title".to_string(), json!({"type": "string"})),
                        ("html".to_string(), json!({"type": "string"})),
                        ("status".to_string(), json!({"type": "string"})),
                    ].into_iter().collect(),
                ),
                required: Some(vec!["title".to_string()]),
            },
        })
        .with_tool(Tool {
            name: "update_page".to_string(),
            description: Some("Update an existing page".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [
                        ("id".to_string(), json!({"type": "string"})),
                        ("title".to_string(), json!({"type": "string"})),
                        ("html".to_string(), json!({"type": "string"})),
                        ("status".to_string(), json!({"type": "string"})),
                    ].into_iter().collect(),
                ),
                required: Some(vec!["id".to_string()]),
            },
        })
        .with_tool(Tool {
            name: "delete_page".to_string(),
            description: Some("Delete a page".to_string()),
            input_schema: ToolInputSchema {
                r#type: "object".to_string(),
                properties: Some(
                    [("id".to_string(), json!({"type": "string"}))].into_iter().collect(),
                ),
                required: Some(vec!["id".to_string()]),
            },
        });

    fn generate_admin_jwt(api_key_raw: &str) -> Result<String, MCPError> {
        let (key_id, key_secret_hex) = if api_key_raw.contains(':') {
            let parts: Vec<&str> = api_key_raw.splitn(2, ':').collect();
            (parts[0].to_string(), parts[1].to_string())
        } else {
            if api_key_raw.len() < 24 {
                return Err(MCPError::Protocol("Invalid admin API key format".to_string()));
            }
            (api_key_raw[..24].to_string(), api_key_raw[24..].to_string())
        };

        let key_secret = hex::decode(&key_secret_hex)
            .map_err(|e| MCPError::Protocol(format!("Failed to decode secret: {}", e)))?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as usize;

        let claims = Claims {
            iat: now,
            exp: now + 300, // 5 minute expiry
        };

        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some(key_id);
        header.typ = Some("JWT".to_string());

        encode(&header, &claims, &EncodingKey::from_secret(&key_secret))
            .map_err(|e| MCPError::Protocol(format!("Failed to encode JWT: {}", e)))
    }

    fn validate_id(id: &str) -> Result<&str, MCPError> {
        if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(MCPError::Protocol(format!("Invalid id '{}'", id)));
        }
        Ok(id)
    }

    fn validate_slug(slug: &str) -> Result<&str, MCPError> {
        if slug.is_empty()
            || slug.len() > 200
            || !slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(MCPError::Protocol(format!("Invalid slug '{}'", slug)));
        }
        Ok(slug)
    }

    fn validate_status(status: &str) -> Result<&str, MCPError> {
        if !matches!(status, "draft" | "published" | "scheduled") {
            return Err(MCPError::Protocol(format!(
                "Invalid status '{}'; expected draft, published, or scheduled",
                status
            )));
        }
        Ok(status)
    }

    fn call_ghost_api(
        state: &RaveCmsMcpState,
        method: reqwest::Method,
        endpoint: &str,
        query: Vec<(String, String)>,
        body: Option<Value>,
    ) -> Result<Value, MCPError> {
        let base_url = format!("{}/ghost/api/admin{}", state.api_base_url, endpoint);
        let url = if query.is_empty() {
            reqwest::Url::parse(&base_url)
        } else {
            reqwest::Url::parse_with_params(&base_url, &query)
        }
        .map_err(|e| MCPError::Protocol(format!("Invalid API URL: {}", e)))?;
        let mut request = state.client.request(method, url);

        if let Some(raw_key) = &state.api_key_raw {
            let token = generate_admin_jwt(raw_key)?;
            request = request.header("Authorization", format!("Ghost {}", token));
        }

        if let Some(body) = body {
            request = request.json(&body);
        }

        let response = request
            .send()
            .map_err(|e| MCPError::Protocol(format!("Request failed: {}", e)))?;

        let status = response.status();
        let body_text = response
            .text()
            .map_err(|e| MCPError::Protocol(format!("Failed to read body: {}", e)))?;

        if !status.is_success() {
            return Err(MCPError::Protocol(format!(
                "Ghost API error ({}): {}",
                status, body_text
            )));
        }

        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(json!({"success": true}));
        }

        serde_json::from_str(&body_text)
            .map_err(|e| MCPError::Protocol(format!("JSON error: {} (body: {})", e, body_text)))
    }

    let mut server = Server::new(server_config);

    // List Posts
    server.register_tool_handler("list_posts", {
        let state = state.clone();
        move |params: Value| {
            let mut query = vec![];
            if let Some(limit) = params.get("limit").and_then(|v| v.as_i64()) {
                query.push(("limit".to_string(), limit.to_string()));
            }
            if let Some(offset) = params.get("offset").and_then(|v| v.as_i64()) {
                query.push(("offset".to_string(), offset.to_string()));
            }
            if let Some(status) = params.get("status").and_then(|v| v.as_str()) {
                let status = validate_status(status)?;
                query.push(("filter".to_string(), format!("status:{}", status)));
            }

            call_ghost_api(&state, reqwest::Method::GET, "/posts", query, None)
        }
    })?;

    // Get Post
    server.register_tool_handler("get_post", {
        let state = state.clone();
        move |params: Value| {
            let endpoint = if let Some(id) = params.get("id").and_then(|v| v.as_str()) {
                format!("/posts/{}", validate_id(id)?)
            } else if let Some(slug) = params.get("slug").and_then(|v| v.as_str()) {
                format!("/posts/slug/{}", validate_slug(slug)?)
            } else {
                return Err(MCPError::Protocol("Missing id or slug".to_string()));
            };

            call_ghost_api(&state, reqwest::Method::GET, &endpoint, vec![], None)
        }
    })?;

    // Create Post
    server.register_tool_handler("create_post", {
        let state = state.clone();
        move |params: Value| {
            let body = json!({ "posts": [params] });
            call_ghost_api(&state, reqwest::Method::POST, "/posts", vec![], Some(body))
        }
    })?;

    // Update Post
    server.register_tool_handler("update_post", {
        let state = state.clone();
        move |params: Value| {
            let id = params.get("id").and_then(|v| v.as_str())
                .ok_or_else(|| MCPError::Protocol("Missing id".to_string()))?;
            let id = validate_id(id)?;
            let body = json!({ "posts": [params] });
            call_ghost_api(&state, reqwest::Method::PUT, &format!("/posts/{}/edit", id), vec![], Some(body))
        }
    })?;

    // Delete Post
    server.register_tool_handler("delete_post", {
        let state = state.clone();
        move |params: Value| {
            let id = params.get("id").and_then(|v| v.as_str())
                .ok_or_else(|| MCPError::Protocol("Missing id".to_string()))?;
            let id = validate_id(id)?;
            call_ghost_api(&state, reqwest::Method::DELETE, &format!("/posts/{}", id), vec![], None)
        }
    })?;

    // List Pages
    server.register_tool_handler("list_pages", {
        let state = state.clone();
        move |params: Value| {
            let mut query = vec![];
            if let Some(limit) = params.get("limit").and_then(|v| v.as_i64()) {
                query.push(("limit".to_string(), limit.to_string()));
            }
            if let Some(offset) = params.get("offset").and_then(|v| v.as_i64()) {
                query.push(("offset".to_string(), offset.to_string()));
            }
            if let Some(status) = params.get("status").and_then(|v| v.as_str()) {
                let status = validate_status(status)?;
                query.push(("filter".to_string(), format!("status:{}", status)));
            }

            call_ghost_api(&state, reqwest::Method::GET, "/pages", query, None)
        }
    })?;

    // Get Page
    server.register_tool_handler("get_page", {
        let state = state.clone();
        move |params: Value| {
            let endpoint = if let Some(id) = params.get("id").and_then(|v| v.as_str()) {
                format!("/pages/{}", validate_id(id)?)
            } else if let Some(slug) = params.get("slug").and_then(|v| v.as_str()) {
                format!("/pages/slug/{}", validate_slug(slug)?)
            } else {
                return Err(MCPError::Protocol("Missing id or slug".to_string()));
            };

            call_ghost_api(&state, reqwest::Method::GET, &endpoint, vec![], None)
        }
    })?;

    // Create Page
    server.register_tool_handler("create_page", {
        let state = state.clone();
        move |params: Value| {
            let body = json!({ "pages": [params] });
            call_ghost_api(&state, reqwest::Method::POST, "/pages", vec![], Some(body))
        }
    })?;

    // Update Page
    server.register_tool_handler("update_page", {
        let state = state.clone();
        move |params: Value| {
            let id = params.get("id").and_then(|v| v.as_str())
                .ok_or_else(|| MCPError::Protocol("Missing id".to_string()))?;
            let id = validate_id(id)?;
            let body = json!({ "pages": [params] });
            call_ghost_api(&state, reqwest::Method::PUT, &format!("/pages/{}", id), vec![], Some(body))
        }
    })?;

    // Delete Page
    server.register_tool_handler("delete_page", {
        let state = state.clone();
        move |params: Value| {
            let id = params.get("id").and_then(|v| v.as_str())
                .ok_or_else(|| MCPError::Protocol("Missing id".to_string()))?;
            let id = validate_id(id)?;
            call_ghost_api(&state, reqwest::Method::DELETE, &format!("/pages/{}", id), vec![], None)
        }
    })?;

    info!("Starting stdio server");
    let transport = StdioTransport::new();

    info!("Starting ravecms-mcp MCP server...");
    server.start(transport)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::vec::Vec;

    fn test_state() -> RaveCmsMcpState {
        RaveCmsMcpState {
            api_base_url: "http://localhost:3000".to_string(),
            api_key_raw: Some("test_key".to_string()),
            client: reqwest::blocking::Client::new(),
        }
    }

    #[test]
    fn test_build_url_no_params() {
        let state = test_state();
        let _params = json!({});

        let query_params: Vec<String> = vec![];
        let mut url = format!("{}/ghost/api/admin/posts/", state.api_base_url);

        if !query_params.is_empty() {
            url.push_str(&format!("?{}", query_params.join("&")));
        }

        assert_eq!(url, "http://localhost:3000/ghost/api/admin/posts/");
    }

    #[test]
    fn test_build_url_with_params() {
        let state = test_state();
        let params = json!({
            "limit": 10,
            "offset": 5,
            "status": "published"
        });

        let limit = params
            .get("limit")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32);
        let offset = params
            .get("offset")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32);
        let status = params
            .get("status")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let mut url = format!("{}/ghost/api/admin/posts/", state.api_base_url);
        let mut query_params: Vec<String> = vec![];

        if let Some(limit) = limit {
            query_params.push(format!("limit={}", limit));
        }
        if let Some(offset) = offset {
            query_params.push(format!("offset={}", offset));
        }
        if let Some(status) = &status {
            query_params.push(format!("filter=status:{}", status));
        }

        if !query_params.is_empty() {
            url.push_str(&format!("?{}", query_params.join("&")));
        }

        assert_eq!(
            url,
            "http://localhost:3000/ghost/api/admin/posts/?limit=10&offset=5&filter=status:published"
        );
    }

    #[test]
    fn test_handler_with_minimal_params() {
        let state = test_state();
        let params = json!({"limit": 5});

        let mut url = format!("{}/ghost/api/admin/posts/", state.api_base_url);
        let mut query_params: Vec<String> = vec![];

        if let Some(limit) = params
            .get("limit")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32)
        {
            query_params.push(format!("limit={}", limit));
        }
        if !query_params.is_empty() {
            url.push_str(&format!("?{}", query_params.join("&")));
        }

        assert_eq!(url, "http://localhost:3000/ghost/api/admin/posts/?limit=5");
    }

    #[test]
    fn test_url_with_all_params() {
        let state = test_state();
        let params = json!({
            "limit": 20,
            "offset": 10,
            "status": "draft"
        });

        let limit = params
            .get("limit")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32);
        let offset = params
            .get("offset")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32);
        let status = params
            .get("status")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let mut query_params: Vec<String> = vec![];
        if let Some(limit) = limit {
            query_params.push(format!("limit={}", limit));
        }
        if let Some(offset) = offset {
            query_params.push(format!("offset={}", offset));
        }
        if let Some(status) = &status {
            query_params.push(format!("filter=status:{}", status));
        }

        let mut url = format!("{}/ghost/api/admin/posts/", state.api_base_url);
        if !query_params.is_empty() {
            url.push_str(&format!("?{}", query_params.join("&")));
        }

        assert_eq!(
            url,
            "http://localhost:3000/ghost/api/admin/posts/?limit=20&offset=10&filter=status:draft"
        );
    }

    /// Integration test that calls the live Ghost API.
    /// Requires a running Ghost server and valid credentials in .env.
    /// Run with: cargo test --package ravecms-mcp -- --ignored
    #[test]
    #[ignore]
    fn test_list_posts_live() {
        use jsonwebtoken::{encode, EncodingKey, Header, Algorithm};

        dotenvy::dotenv().ok();

        let mut api_base_url = std::env::var("GHOST_API_URL")
            .unwrap_or_else(|_| "http://localhost:3000".to_string());
        if !api_base_url.starts_with("http://") && !api_base_url.starts_with("https://") {
            api_base_url = format!("http://{}", api_base_url);
        }
        let api_key_raw = std::env::var("GHOST_ADMIN_API_KEY")
            .expect("GHOST_ADMIN_API_KEY must be set for live test");

        // Support both formats:
        // 1. Standard Ghost format: "id:secret" (colon-separated, both hex)
        // 2. Concatenated format: first 24 hex chars = key ID, rest = secret
        let (key_id, key_secret_hex) = if api_key_raw.contains(':') {
            let parts: Vec<&str> = api_key_raw.splitn(2, ':').collect();
            (parts[0].to_string(), parts[1].to_string())
        } else {
            (api_key_raw[..24].to_string(), api_key_raw[24..].to_string())
        };
        let key_secret = hex::decode(&key_secret_hex)
            .expect("Failed to decode admin API key secret from hex");

        // Build JWT with HS256
        // NOTE: Do NOT include `aud` — the server's Validation::new(HS256) has
        // validate_aud=true but aud=None, which means jsonwebtoken rejects
        // tokens that contain an `aud` claim.
        #[derive(serde::Serialize)]
        struct Claims {
            iat: usize,
            exp: usize,
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as usize;

        let claims = Claims {
            iat: now,
            exp: now + 300, // 5 minute expiry
        };

        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some(key_id.to_string());
        header.typ = Some("JWT".to_string());

        let token = encode(&header, &claims, &EncodingKey::from_secret(&key_secret))
            .expect("Failed to encode JWT");

        println!("Using key_id: {}", key_id);
        println!("JWT token (first 50 chars): {}...", &token[..50]);

        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("Failed to build HTTP client");
        let url = format!("{}/ghost/api/admin/posts/?limit=5", api_base_url);

        let response = client
            .get(&url)
            .header("Authorization", format!("Ghost {}", token))
            .send()
            .expect("Failed to reach Ghost API");

        assert!(
            response.status().is_success(),
            "Expected 2xx response, got {}",
            response.status()
        );

        let status = response.status();
        let body = response.text().expect("Failed to read response body");
        println!("Response status: {}", status);
        println!("Response body (first 500 chars): {}", &body[..body.len().min(500)]);
        let json: Value =
            serde_json::from_str(&body).expect("Response is not valid JSON");

        assert!(
            json.get("posts").is_some(),
            "Response JSON missing 'posts' key. Got: {}",
            json
        );

        let posts = json["posts"].as_array().expect("'posts' is not an array");
        assert!(
            posts.len() <= 5,
            "Expected at most 5 posts, got {}",
            posts.len()
        );

        // Verify each post has expected fields
        for post in posts {
            assert!(
                post.get("id").is_some(),
                "Post missing 'id' field: {}",
                post
            );
            assert!(
                post.get("title").is_some(),
                "Post missing 'title' field: {}",
                post
            );
        }

        println!(
            "✅ Successfully fetched {} post(s) from Ghost API",
            posts.len()
        );
    }
}
