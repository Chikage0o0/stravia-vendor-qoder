use crate::{Region, auth, messages, protocol};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use stravia_vendor_common::common;
use stravia_vendor_sdk::{
    ConfigValidationResponse, DiscoverRequest, DiscoverResponse, DiscoveredModel, ErrorKind,
    GuestHost, PluginError, ProviderSnapshot, ValidationIssue, read_http_body,
};
fn invalid(message: &str) -> PluginError {
    common::plugin_error(ErrorKind::Invalid, message)
}
fn malformed(message: &str) -> PluginError {
    common::plugin_error(ErrorKind::upstream_unknown(), message)
}
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 200 && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}
pub(crate) fn validate(options: &BTreeMap<String, Value>) -> ConfigValidationResponse {
    let mut issues = protocol::validate_client_options(options);
    if options
        .keys()
        .any(|k| !matches!(k.as_str(), "machine_os" | "machine_hostname"))
    {
        issues.push(ValidationIssue {
            field: None,
            code: "unknown_option".into(),
            message: messages::invalid_options(),
        });
    }
    ConfigValidationResponse {
        issues,
        proposed_base_url: None,
        normalized_options: None,
        fallback_options: None,
    }
}
pub(crate) fn discover(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    region: Region,
    request: DiscoverRequest,
) -> Result<DiscoverResponse, PluginError> {
    if request.cursor.is_some() {
        return Err(invalid("Qoder model discovery is not paginated"));
    }
    if !validate(&provider.options).issues.is_empty() {
        return Err(invalid("invalid Qoder model options"));
    }
    let identity = auth::identity(provider, region)?;
    let result = if let Some(rows) = provider.operation_metadata.get("static_models") {
        let rows = rows
            .as_array()
            .ok_or_else(|| invalid("static_models must be an array"))?;
        let entries = rows
            .iter()
            .map(|row| {
                row.as_str()
                    .map(|id| json!({"key": id}))
                    .ok_or_else(|| invalid("static_models entries must be string model IDs"))
            })
            .collect::<Result<Vec<_>, PluginError>>()?;
        parse_models(&entries, "administrator")?
    } else {
        let mut http = protocol::prepare(
            region,
            &identity,
            "GET",
            "/api/v2/model/list",
            &[],
            None,
            None,
        )?;
        protocol::add_client_headers(
            &mut http.headers,
            &provider.options,
            &identity.machine_id,
            false,
        )?;
        let response = protocol::start_http(host, http)?;
        let status = response.status()?;
        let headers = response.headers()?;
        let bytes = read_http_body(&response, 8 * 1024 * 1024)?;
        if !(200..300).contains(&status) {
            let mut error = common::upstream_error(status, &headers, &bytes);
            error.message = format!("Qoder model discovery HTTP {status}");
            return Err(error);
        }
        let manifest = protocol::decode_server_response(&bytes)?;
        let rows = manifest
            .get("assistant")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("Qoder catalog has no assistant scene"))?;
        parse_models(rows, "account-catalog")?
    };
    Ok(result)
}
fn parse_models(rows: &[Value], source: &str) -> Result<DiscoverResponse, PluginError> {
    let mut models = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        if row
            .get("enable")
            .is_some_and(|v| v == &json!(false) || v == &json!(0))
        {
            continue;
        }
        let id = row
            .get("key")
            .or_else(|| row.get("model_key"))
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("catalog model key missing"))?;
        if !valid_id(id) || !seen.insert(id) {
            return Err(malformed(
                "catalog contains invalid or duplicate model keys",
            ));
        }
        let model_source = row
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("system");
        let mut config = json!({"key":id,"display_name":row.get("display_name").or_else(||row.get("name")).and_then(Value::as_str).unwrap_or(id),"model":"","format":row.get("format").and_then(Value::as_str).unwrap_or("openai"),"is_vl":row.get("is_vl").and_then(Value::as_bool).unwrap_or(false),"is_reasoning":row.get("is_reasoning").and_then(Value::as_bool).unwrap_or(false),"api_key":"","url":"","source":model_source});
        config["max_input_tokens"] = json!(
            row.get("max_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(200_000)
        );
        if let Some(outer_provider) = row.get("outer_provider").filter(|value| !value.is_null()) {
            if let Some(config) = config.as_object_mut() {
                config.remove("model");
            }
            config["outer_provider"] = outer_provider.clone();
        }
        // 目录展示与推理白名单使用同一组规范档位，包括嵌套 thinking_config。
        let (efforts, default) = reasoning(row);
        let supports_reasoning = row.get("is_reasoning").and_then(Value::as_bool);
        let inferred_reasoning = efforts
            .as_ref()
            .is_some_and(|levels| levels.iter().any(|level| level != "none"));
        if inferred_reasoning {
            config["is_reasoning"] = json!(true);
        }
        if let Some(values) = &efforts {
            config["efforts"] = json!(values);
        }
        if let Some(value) = &default {
            config["default_effort"] = json!(value);
        }
        let default_window = row
            .get("default_context_window")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .or_else(|| {
                row.get("context_config")?
                    .as_object()?
                    .values()
                    .filter(|tier| truth(tier.get("is_default")))
                    .filter_map(|tier| tier.get("token_count")?.as_u64().filter(|n| *n > 0))
                    .min()
            });
        if let Some(window) = default_window {
            config["default_context_window"] = json!(window);
        }
        if let Some(limit) = row.get("max_output_tokens").and_then(Value::as_u64) {
            config["max_output_tokens"] = json!(limit);
        }
        let config_reasoning = config["is_reasoning"].clone();
        let mut metadata = BTreeMap::from([
            ("qoder_catalog_source".into(), json!(source)),
            ("qoder_source".into(), json!(model_source)),
            ("qoder_model_config".into(), config),
        ]);
        if row
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("openai")
            == "openai"
        {
            metadata.insert("tool_call".into(), json!(true));
        }
        if inferred_reasoning || supports_reasoning.is_some() {
            metadata.insert("reasoning".into(), config_reasoning);
        }
        if let Some(images) = row.get("is_vl").and_then(Value::as_bool) {
            metadata.insert("modalities".into(),json!({"input":if images {vec!["text","image"]} else {vec!["text"]},"output":["text"]}));
        }
        let mut limit = serde_json::Map::new();
        for (field, key) in [
            ("max_input_tokens", "input"),
            ("max_output_tokens", "output"),
        ] {
            if let Some(value) = row.get(field).and_then(Value::as_u64) {
                limit.insert(key.into(), json!(value));
            }
        }
        if let Some(contexts) = row.get("context_config").and_then(Value::as_object) {
            let tokens: BTreeSet<u64> = contexts
                .values()
                .filter_map(|v| v.get("token_count").and_then(Value::as_u64))
                .filter(|v| *v > 0)
                .collect();
            if let Some(max) = tokens.last() {
                limit.insert("context".into(), json!(max));
            }
        }
        if !limit.is_empty() {
            metadata.insert("limit".into(), Value::Object(limit));
        }
        if let Some(values) = efforts {
            metadata.insert("reasoning_efforts".into(), json!(values));
        }
        if let Some(default) = default {
            metadata.insert("reasoning_default_effort".into(), json!(default));
        }
        models.push(DiscoveredModel {
            id: id.into(),
            display_name: row
                .get("display_name")
                .or_else(|| row.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(id)
                .into(),
            family: None,
            selector: None,
            capabilities: Vec::new(),
            metadata,
        });
    }
    Ok(DiscoverResponse {
        models,
        next_cursor: None,
    })
}
fn truth(value: Option<&Value>) -> bool {
    value.and_then(Value::as_bool) == Some(true)
}
fn reasoning(row: &Value) -> (Option<Vec<String>>, Option<String>) {
    let thinking = row
        .get("thinking_config")
        .or_else(|| row.get("thinkingConfig"));
    let enabled = thinking.and_then(|t| t.get("enabled").or_else(|| t.get("enabledConfig")));
    let names = [
        "efforts",
        "reasoning_efforts",
        "reasoningEfforts",
        "reasoning_effort_levels",
        "reasoningEffortLevels",
        "effort_level",
        "effortLevel",
        "effort_levels",
        "effortLevels",
        "supported_efforts",
        "supportedEfforts",
        "supported_effort_levels",
        "supportedEffortLevels",
        "levels",
    ];
    let effort = [Some(row), thinking, enabled]
        .into_iter()
        .flatten()
        .find_map(|scope| names.iter().find_map(|name| scope.get(*name)));
    let accepted = |s: &str| matches!(s, "none" | "low" | "medium" | "high" | "xhigh" | "max");
    let mut values = Vec::<String>::new();
    let mut default = row
        .get("default_effort")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(effort) = effort {
        match effort {
            Value::Array(array) => values.extend(
                array
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| accepted(s))
                    .map(str::to_owned),
            ),
            Value::String(text) => values.extend(
                text.split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|s| accepted(s))
                    .map(str::to_owned),
            ),
            Value::Object(map) => {
                for (name, config) in map {
                    if accepted(name) {
                        values.push(name.clone());
                        if default.is_none()
                            && truth(config.get("is_default").or_else(|| config.get("isDefault")))
                        {
                            default = Some(name.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if (truth(row.get("supports_disabled"))
        || thinking
            .and_then(|t| t.get("disabled"))
            .is_some_and(|v| !v.is_null() && v != &json!(false)))
        && !values.iter().any(|v| v == "none")
    {
        values.insert(0, "none".into());
    }
    let mut seen = BTreeSet::new();
    values.retain(|v| seen.insert(v.clone()));
    // 未声明不限制档位；显式空列表（包括全被过滤）不允许发送任何档位。
    let declared = effort.is_some_and(|value| !value.is_null()) || !values.is_empty();
    (declared.then_some(values), default)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_and_nonassistant_models_cannot_be_created_from_ids() {
        let result = parse_models(
            &[
                json!({"key":"enabled","is_vl":true,"max_input_tokens":100}),
                json!({"key":"disabled","enable":0}),
            ],
            "account-catalog",
        )
        .unwrap();
        assert_eq!(
            result
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["enabled"]
        );
        assert_eq!(result.models[0].metadata["limit"]["input"], json!(100));
    }
    #[test]
    fn removed_options_are_invalid() {
        for (key, value) in [
            ("model_ids", json!("synthetic-model")),
            ("auto_paid_on_rate_limit", json!(true)),
        ] {
            let result = validate(&BTreeMap::from([(key.into(), value)]));
            assert_eq!(result.issues.len(), 1);
            assert_eq!(result.issues[0].code, "unknown_option");
        }
    }
    #[test]
    fn catalog_default_context_selects_the_explicit_window_before_tiers() {
        let tiers = json!({"short":{"is_default":true,"token_count":96000}});
        let rows = [
            json!({"key":"tier","context_config":tiers}),
            json!({"key":"explicit","context_config":tiers,"default_context_window":128000}),
        ];
        let catalog = parse_models(&rows, "account-catalog").unwrap();
        for (model, window) in catalog.models.iter().zip([96000, 128000]) {
            assert_eq!(
                model.metadata["qoder_model_config"]["default_context_window"],
                window
            );
        }
    }

    #[test]
    fn official_thinking_map_controls_off_and_default() {
        let row = json!({"key":"test","thinking_config":{"enabled":{"efforts":{"low":{"is_default":false},"medium":{"is_default":true},"high":{"is_default":false}}},"disabled":{"is_default":false}}});
        let page = parse_models(&[row], "account-catalog").unwrap();
        let metadata = &page.models[0].metadata;
        assert!(
            metadata["reasoning_efforts"]
                .as_array()
                .unwrap()
                .contains(&json!("none"))
        );
        assert_eq!(metadata["reasoning"], true);
        assert_eq!(metadata["qoder_model_config"]["is_reasoning"], true);
        assert_eq!(metadata["reasoning_default_effort"], "medium");
        assert_eq!(
            metadata["qoder_model_config"]["efforts"],
            metadata["reasoning_efforts"]
        );
        assert_eq!(metadata["qoder_model_config"]["default_effort"], "medium");
        let (values, _) = reasoning(
            &json!({"thinking_config":{"enabled":{"efforts":["low","high"]},"disabled":false}}),
        );
        assert_eq!(values.unwrap(), vec!["low", "high"]);
        assert_eq!(reasoning(&json!({})).0, None);
        assert_eq!(reasoning(&json!({"efforts":["unknown"]})).0, Some(vec![]));
    }
}
