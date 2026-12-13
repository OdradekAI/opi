//! OpenCode's session options at the same provider loopback seam as other wires.

use serde_json::{Map, Value, json};

pub(super) fn cases(fixture: &Value, family: &str) -> Value {
    let Some(models) = fixture["models"][family].as_object() else {
        return Value::Null;
    };
    let mut cases = Map::new();
    for (provider, model_id) in models {
        for (name, input) in fixture["builtinCases"].as_object().unwrap() {
            let mut input = input.clone();
            input["opencodeBuiltin"] = json!(true);
            input["openCodeChat"] = json!(true);
            input["provider"] = json!(provider);
            input["modelId"] = model_id.clone();
            if input["exactOverlayError"] == true && family != "gemini" {
                input["headerError"] = json!(true);
            }
            cases.insert(format!("{}_{}", provider.replace('-', "_"), name), input);
        }
    }
    for (name, input) in fixture["adapterCases"].as_object().unwrap() {
        if input["only"].as_str().is_some_and(|only| only != family) {
            continue;
        }
        let mut input = input.clone();
        input["provider"] = json!(family);
        input["openCodeChat"] = json!(true);
        cases.insert(format!("opencode_{name}"), input);
    }
    Value::Object(cases)
}

pub(super) fn check(family: &str, case: &str, spec: &Value, run: &Value) -> Vec<String> {
    let call = &run["call"];
    let mut prefix = Vec::new();
    if matches!(
        spec["entry"].as_str(),
        Some("models-simple" | "prepared" | "typed")
    ) {
        prefix.push(json!(["resolver"]));
    }
    if let Some(input) = spec.get("transformExpected") {
        prefix.push(json!(["headers", input]));
        prefix.push(json!(["headers_return"]));
    }
    prefix.push(json!(["payload"]));
    let hooks = call["hooks"].as_array().unwrap();
    if spec["headerError"] == true {
        let rejection = &call["result"];
        if run["requests"] == json!([])
            && *hooks == prefix
            && call["events"] == json!([["error"]])
            && rejection["stop"] == "error"
            && rejection["text"] == ""
            && rejection["request_rejected"] == true
            && rejection["error"].as_str().is_some_and(|error| {
                error.to_ascii_lowercase().contains(
                    spec["headerErrorName"]
                        .as_str()
                        .unwrap_or("x-opencode-session"),
                ) && !error.contains("private-fixture")
            })
        {
            return Vec::new();
        }
        return vec![format!(
            "{case}: expected a local redacted session header rejection after payload"
        )];
    }
    let mut failures = super::check_rust(family, case, run);
    if family != "gemini" {
        prefix.push(json!(["response", 200, "accepted"]));
    }
    if !hooks.starts_with(&prefix)
        || hooks
            .iter()
            .skip(prefix.len())
            .any(|event| event[0] != "raw")
    {
        failures.push(format!(
            "{case}: unexpected order or input of resolver, headers and payload callbacks"
        ));
    }
    let sent = &run["requests"][0];
    if sent.get("opencode_session") != spec.get("opencodeSessionHeader")
        || sent.get("options_headers") != spec.get("observeHeaders")
    {
        failures.push(format!(
            "{case}: unexpected session or option header on the wire"
        ));
    }
    if sent.get("host_matches_peer") != Some(&json!(true)) {
        failures.push(format!("{case}: different endpoint authority"));
    }
    failures
}
