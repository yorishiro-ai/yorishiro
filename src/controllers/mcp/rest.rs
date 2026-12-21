//! MCP tools backed by explicitly selected REST operations.

use std::sync::Arc;

use aide::{openapi::OpenApi, transform::TransformOperation};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header, request::Parts},
};
use rmcp::{
    ErrorData,
    handler::server::{
        router::tool::{ToolRoute, ToolRouter},
        tool::ToolCallContext,
    },
    model::{CallToolResult, ContentBlock, Tool},
};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use super::YorishiroMcpServer;
use crate::controllers::extractors::{AuthenticationFailure, InvalidAuthParameters};
use crate::controllers::middleware::access_log;
use crate::error::mcp_internal;
use crate::models::iam::policy::Service;

const TOOL_NAME: &str = "x-yorishiro-mcp-tool";
const JSON_QUERY: &str = "x-yorishiro-json-query";

pub(crate) fn document_tool<'a>(
    mut operation: TransformOperation<'a>,
    name: &str,
    description: &str,
) -> TransformOperation<'a> {
    operation
        .inner_mut()
        .extensions
        .insert(TOOL_NAME.into(), name.into());
    operation.description(description)
}

pub(super) fn tools(
    api: &OpenApi,
    router: &Router,
) -> loco_rs::Result<ToolRouter<YorishiroMcpServer>> {
    let document = serde_json::to_value(api).map_err(loco_rs::Error::wrap)?;
    let mut tools = ToolRouter::new();
    let Some(paths) = document["paths"].as_object() else {
        return Ok(tools);
    };
    for (path, routes) in paths {
        for (method, operation) in routes.as_object().into_iter().flatten() {
            let Some(name) = operation[TOOL_NAME].as_str() else {
                continue;
            };
            let method = match method.as_str() {
                "get" => Method::GET,
                "post" => Method::POST,
                "put" => Method::PUT,
                "patch" => Method::PATCH,
                "delete" => Method::DELETE,
                _ => return Err(invalid_operation(name, "unsupported HTTP method")),
            };
            // A licence-gated route is bridged only when the MCP policy hides its
            // tool without a licence, which it does for marketplace actions.
            let licence_gated = operation["x-yorishiro-licence-required"] == true;
            let hidden_without_licence = super::policy::action_for_tool(name)
                .is_some_and(|action| action.service() == Service::Marketplace);
            if !path.starts_with("/api/")
                || !operation["security"].as_array().is_some_and(|security| {
                    security
                        .iter()
                        .any(|requirement| requirement.get("session_bearer").is_some())
                })
                || (licence_gated && !hidden_without_licence)
                || tools.map.contains_key(name)
            {
                return Err(invalid_operation(name, "unsafe or duplicate operation"));
            }
            tools.add_route(RestOperation::register(
                name,
                path,
                method,
                operation,
                &document,
                router.clone(),
            )?);
        }
    }
    Ok(tools)
}

fn invalid_operation(name: &str, reason: &str) -> loco_rs::Error {
    loco_rs::Error::Message(format!(
        "unsupported OpenAPI operation for MCP tool {name}: {reason}"
    ))
}

struct Parameter {
    name: String,
    path: bool,
    json: bool,
}

impl Parameter {
    fn from_openapi(tool: &str, parameter: &Value) -> loco_rs::Result<Option<(Self, Value)>> {
        let name = parameter["name"]
            .as_str()
            .ok_or_else(|| invalid_operation(tool, "parameter has no name"))?;
        let path = match parameter["in"].as_str() {
            Some("path") => true,
            Some("query") => false,
            // The MCP server already exposes workspace selection and forwards its header.
            Some("header") if name == crate::models::access_keys::WORKSPACE_HEADER => {
                return Ok(None);
            }
            _ => {
                return Err(invalid_operation(
                    tool,
                    "parameter is not a path or query parameter",
                ));
            }
        };
        let mut schema = parameter["schema"].clone();
        if !schema.is_object() {
            return Err(invalid_operation(
                tool,
                &format!("parameter {name} has no schema"),
            ));
        }
        let json = schema[JSON_QUERY] == true;
        if json {
            schema = json!({"description": "JSON containment filter matched against entity data."});
        }
        Ok(Some((
            Self {
                name: name.to_owned(),
                path,
                json,
            },
            schema,
        )))
    }
}

struct RestOperation {
    router: Router,
    path: String,
    method: Method,
    parameters: Vec<Parameter>,
    body: RequestBody,
    /// The media type the REST operation documents for its body.
    content_type: header::HeaderValue,
    validator: jsonschema::Validator,
}

/// How the tool arguments become the REST request body.
enum RequestBody {
    /// The operation takes no body.
    None,
    /// The body holds these fields, taken from the arguments.
    Fields(Vec<String>),
    /// The body is an open object; every argument that is not a path or query parameter goes into it.
    Whole,
}

/// The media type and schema of a request body: JSON when documented, otherwise the only media type.
fn body_media<'a>(name: &str, operation: &'a Value) -> loco_rs::Result<(&'a str, &'a Value)> {
    let content = &operation["requestBody"]["content"];
    let single = content
        .as_object()
        .filter(|media| media.len() == 1)
        .and_then(|media| media.iter().next());
    content
        .get("application/json")
        .map(|media| ("application/json", &media["schema"]))
        .or_else(|| single.map(|(media_type, media)| (media_type.as_str(), &media["schema"])))
        .ok_or_else(|| invalid_operation(name, "request body must document a JSON schema"))
}

impl RestOperation {
    fn register(
        name: &str,
        path: &str,
        method: Method,
        operation: &Value,
        document: &Value,
        router: Router,
    ) -> loco_rs::Result<ToolRoute<YorishiroMcpServer>> {
        let has_body = operation["requestBody"].is_object();
        let media = has_body.then(|| body_media(name, operation)).transpose()?;
        let content_type = match media {
            Some((media_type, _)) => header::HeaderValue::from_str(media_type).map_err(|_| {
                invalid_operation(name, "request body media type is not a header value")
            })?,
            None => header::HeaderValue::from_static("application/json"),
        };
        let resolved_body = media.map_or(Value::Null, |(_, schema)| {
            resolve_schema(schema, document).clone()
        });
        if has_body && !is_object_shape(&resolved_body) {
            return Err(invalid_operation(
                name,
                "request body must be a JSON object",
            ));
        }
        let mut input = if has_body {
            resolved_body
        } else {
            json!({"type": "object"})
        };
        let plain_body = input["type"] == "object";
        let mut properties = input["properties"].as_object().cloned().unwrap_or_default();
        let body = if !has_body {
            RequestBody::None
        } else if plain_body && !is_open_object(&input) {
            RequestBody::Fields(properties.keys().cloned().collect())
        } else {
            RequestBody::Whole
        };
        let mut required = input["required"].as_array().cloned().unwrap_or_default();
        let mut parameters = Vec::new();
        for parameter in operation["parameters"].as_array().into_iter().flatten() {
            let Some((parsed, schema)) = Parameter::from_openapi(name, parameter)? else {
                continue;
            };
            if parameter["required"] == true {
                required.push(parsed.name.clone().into());
            }
            if properties.insert(parsed.name.clone(), schema).is_some() {
                return Err(invalid_operation(
                    name,
                    "parameter overlaps another argument",
                ));
            }
            parameters.push(parsed);
        }
        if !parameters.is_empty() && !plain_body {
            return Err(invalid_operation(
                name,
                "a union request body cannot carry path or query parameters",
            ));
        }
        if plain_body {
            input["properties"] = Value::Object(properties);
            input["required"] = Value::Array(required);
            // The REST extractors reject unknown fields, so a misspelled argument
            // must not silently run the operation without that filter.
            input
                .as_object_mut()
                .expect("input schema is an object")
                .entry("additionalProperties")
                .or_insert(Value::Bool(false));
        } else {
            // A union of objects is still an object; MCP clients read the type.
            input["type"] = Value::String("object".into());
        }
        let input = standalone_schema(input, document);
        let validator = jsonschema::validator_for(&input)
            .map_err(|error| invalid_operation(name, &error.to_string()))?;
        let mut tool = Tool::new(
            name.to_owned(),
            operation["description"].as_str().unwrap_or(name).to_owned(),
            Arc::new(
                input
                    .as_object()
                    .cloned()
                    .ok_or_else(|| invalid_operation(name, "input schema must be an object"))?,
            ),
        );
        tool.output_schema = output_schema(operation, document);
        let operation = Arc::new(Self {
            router,
            path: path.to_owned(),
            method,
            parameters,
            body,
            content_type,
            validator,
        });
        Ok(ToolRoute::new_dyn(tool, move |context| {
            let operation = operation.clone();
            Box::pin(async move { operation.call(context).await.map(Into::into) })
        }))
    }

    async fn call(
        &self,
        context: ToolCallContext<'_, YorishiroMcpServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let parts = context
            .request_context
            .extensions
            .get::<Parts>()
            .ok_or_else(|| ErrorData::invalid_request("HTTP request required", None))?;
        if super::auth::extract_credential(&parts.headers).is_none() {
            access_log::denied();
            return Err(ErrorData::invalid_request(
                "missing or malformed Authorization header",
                None,
            ));
        }
        let mut arguments = Value::Object(context.arguments.unwrap_or_default());
        // REST treats a null query value as absent, so drop it before validation.
        if let Value::Object(fields) = &mut arguments {
            for parameter in &self.parameters {
                if !parameter.path && fields.get(&parameter.name).is_some_and(Value::is_null) {
                    fields.remove(&parameter.name);
                }
            }
        }
        if let Err(error) = self.validator.validate(&arguments) {
            let message = match error.kind() {
                jsonschema::error::ValidationErrorKind::AdditionalProperties { unexpected } => {
                    format!("unknown field `{}`", unexpected.join("`, `"))
                }
                _ => format!("invalid tool arguments at {}", error.instance_path()),
            };
            return Err(ErrorData::invalid_params(message, None));
        }
        let request = self.request(parts, &arguments)?;
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .map_err(mcp_internal)?;
        let status = response.status();
        if let Some(parameters) = response.extensions().get::<InvalidAuthParameters>() {
            return Err(ErrorData::invalid_params(parameters.0.clone(), None));
        }
        if status == StatusCode::UNAUTHORIZED {
            access_log::denied();
            return Err(ErrorData::invalid_request("authentication failed", None));
        }
        // The outer MCP layer owns authentication failures at the protocol level (see the
        // redaction test), and the extractor marks the inner ones. Every other failure,
        // including a handler's 500, keeps the old tools' error-result shape.
        if response
            .extensions()
            .get::<AuthenticationFailure>()
            .is_some()
            && status.is_server_error()
        {
            return Err(ErrorData::internal_error("internal server error", None));
        }
        if access_log::is_denial(status) {
            access_log::denied();
        }
        if status == StatusCode::NO_CONTENT {
            // The REST operation removed or switched something and has nothing to render.
            return super::ok_json(if self.method == Method::DELETE {
                json!({"deleted": true})
            } else {
                json!({})
            });
        }
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .map_err(mcp_internal)?;
        let json = serde_json::from_slice(&body);
        if status.is_success() {
            return super::ok_json(json.map_err(mcp_internal)?);
        }
        Ok(json.map_or_else(
            |_| CallToolResult::error(vec![ContentBlock::text(status.to_string())]),
            super::error_body_to_tool_result,
        ))
    }

    fn request(&self, parts: &Parts, arguments: &Value) -> Result<Request<Body>, ErrorData> {
        let mut path = self.path.clone();
        let mut url = reqwest::Url::parse("http://localhost").map_err(mcp_internal)?;
        for parameter in &self.parameters {
            let value = &arguments[&parameter.name];
            if value.is_null() {
                continue;
            }
            if parameter.path {
                let segment = parameter_segment(value).ok_or_else(|| {
                    ErrorData::invalid_params(format!("invalid {}", parameter.name), None)
                })?;
                path = path.replace(&format!("{{{}}}", parameter.name), &segment);
            } else {
                let encoded = if parameter.json {
                    value.to_string()
                } else {
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned)
                };
                url.query_pairs_mut().append_pair(&parameter.name, &encoded);
            }
        }
        if let Some(query) = url.query() {
            use std::fmt::Write;
            write!(path, "?{query}").map_err(mcp_internal)?;
        }
        let mut builder = Request::builder().uri(path).method(self.method.clone());
        let body = match &self.body {
            RequestBody::None => Body::empty(),
            RequestBody::Fields(fields) => {
                builder = builder.header(header::CONTENT_TYPE, self.content_type.clone());
                let body: Map<_, _> = fields
                    .iter()
                    .filter_map(|field| Some((field.clone(), arguments.get(field)?.clone())))
                    .collect();
                Body::from(serde_json::to_vec(&body).map_err(mcp_internal)?)
            }
            RequestBody::Whole => {
                builder = builder.header(header::CONTENT_TYPE, self.content_type.clone());
                let body: Map<_, _> = arguments
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(name, _)| {
                        !self
                            .parameters
                            .iter()
                            .any(|parameter| parameter.name == name.as_str())
                    })
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                Body::from(serde_json::to_vec(&body).map_err(mcp_internal)?)
            }
        };
        let mut request = builder.body(body).map_err(mcp_internal)?;
        request.extensions_mut().insert(super::McpRestRequest);
        if let Some(id) = access_log::request_id(&parts.extensions) {
            request.headers_mut().insert(
                "x-request-id",
                header::HeaderValue::from_str(id).map_err(mcp_internal)?,
            );
        }
        // The inner request carries its own framing and request id; every other header
        // (including any a custom Authenticator reads) must look like the original.
        for (name, value) in &parts.headers {
            if matches!(
                *name,
                header::HOST
                    | header::CONTENT_LENGTH
                    | header::CONTENT_TYPE
                    | header::TRANSFER_ENCODING
                    | header::CONNECTION
                    | header::COOKIE
            ) || name.as_str() == "x-request-id"
            {
                continue;
            }
            request.headers_mut().append(name.clone(), value.clone());
        }
        Ok(request)
    }
}

fn resolve_schema<'a>(schema: &'a Value, document: &'a Value) -> &'a Value {
    schema["$ref"]
        .as_str()
        .and_then(|reference| document.pointer(reference.strip_prefix('#')?))
        .unwrap_or(schema)
}

/// Whether a schema describes a JSON object, directly or as a union of objects.
fn is_object_shape(schema: &Value) -> bool {
    schema["type"] == "object"
        || ["anyOf", "oneOf", "allOf"].iter().any(|key| {
            schema[*key].as_array().is_some_and(|branches| {
                !branches.is_empty() && branches.iter().all(is_object_shape)
            })
        })
}

/// Whether an object schema accepts properties it does not declare.
fn is_open_object(schema: &Value) -> bool {
    schema["additionalProperties"].is_object()
        || schema["additionalProperties"] == Value::Bool(true)
}

fn output_schema(operation: &Value, document: &Value) -> Option<Arc<Map<String, Value>>> {
    let responses = &operation["responses"];
    let response = ["200", "201", "202"].iter().find_map(|status| {
        let schema = &responses[*status]["content"]["application/json"]["schema"];
        schema.is_object().then_some(schema)
    })?;
    let schema = resolve_schema(response, document);
    (schema["type"] == "object")
        .then(|| {
            standalone_schema(schema.clone(), document)
                .as_object()
                .cloned()
                .map(Arc::new)
        })
        .flatten()
}

fn parameter_segment(value: &Value) -> Option<String> {
    if let Some(number) = value.as_i64() {
        return Some(number.to_string());
    }
    let text = value.as_str()?;
    let mut url = reqwest::Url::parse("http://localhost").ok()?;
    url.path_segments_mut().ok()?.push(text);
    Some(url.path().trim_start_matches('/').to_owned())
}

fn standalone_schema(mut schema: Value, document: &Value) -> Value {
    fn rewrite(schema: &mut Value, document: &Value, definitions: &mut Map<String, Value>) {
        match schema {
            Value::Object(object) => {
                if let Some(Value::String(reference)) = object.get_mut("$ref")
                    && let Some(name) = reference
                        .strip_prefix("#/components/schemas/")
                        .map(str::to_owned)
                {
                    *reference = format!("#/$defs/{name}");
                    if !definitions.contains_key(&name) {
                        definitions.insert(name.clone(), Value::Null);
                        let mut definition = document["components"]["schemas"][&name].clone();
                        rewrite(&mut definition, document, definitions);
                        definitions.insert(name, definition);
                    }
                }
                for child in object.values_mut() {
                    rewrite(child, document, definitions);
                }
            }
            Value::Array(items) => {
                for item in items {
                    rewrite(item, document, definitions);
                }
            }
            _ => {}
        }
    }

    let mut definitions = Map::new();
    rewrite(&mut schema, document, &mut definitions);
    if !definitions.is_empty() {
        schema["$defs"] = Value::Object(definitions);
    }
    schema
}
