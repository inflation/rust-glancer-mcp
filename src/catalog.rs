use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

pub struct Operation {
    pub name: &'static str,
    pub provider: &'static str,
    pub method: &'static str,
    pub args: &'static [&'static str],
}
const FILE: &[&str] = &["file"];
const POINT: &[&str] = &["file", "line", "column"];
const RANGE: &[&str] = &["file", "line", "column", "end_line", "end_column"];
macro_rules! operations {
    ($(($name:literal, $provider:literal, $method:literal, $args:expr)),* $(,)?) => {
        pub static OPERATIONS: &[Operation] = &[$(Operation {name:$name, provider:$provider,method:$method,args:$args}),*];
    };
}
operations![
    ("operations", "", "", &[]),
    ("capabilities", "", "", &[]),
    ("status", "", "", &[]),
    ("hover", "/hoverProvider", "textDocument/hover", POINT),
    (
        "definition",
        "/definitionProvider",
        "textDocument/definition",
        POINT
    ),
    (
        "type_definition",
        "/typeDefinitionProvider",
        "textDocument/typeDefinition",
        POINT
    ),
    (
        "references",
        "/referencesProvider",
        "textDocument/references",
        POINT
    ),
    (
        "implementation",
        "/implementationProvider",
        "textDocument/implementation",
        POINT
    ),
    (
        "document_symbols",
        "/documentSymbolProvider",
        "textDocument/documentSymbol",
        FILE
    ),
    (
        "workspace_symbols",
        "/workspaceSymbolProvider",
        "workspace/symbol",
        &["query"]
    ),
    (
        "document_highlights",
        "/documentHighlightProvider",
        "textDocument/documentHighlight",
        POINT
    ),
    (
        "folding_ranges",
        "/foldingRangeProvider",
        "textDocument/foldingRange",
        FILE
    ),
    (
        "signature_help",
        "/signatureHelpProvider",
        "textDocument/signatureHelp",
        POINT
    ),
    (
        "inlay_hints",
        "/inlayHintProvider",
        "textDocument/inlayHint",
        RANGE
    ),
    (
        "completion",
        "/completionProvider",
        "textDocument/completion",
        POINT
    ),
    (
        "completion_resolve",
        "/completionProvider/resolveProvider",
        "completionItem/resolve",
        &["item"]
    ),
    (
        "semantic_tokens",
        "/semanticTokensProvider/full",
        "textDocument/semanticTokens/full",
        FILE
    ),
    (
        "semantic_tokens_range",
        "/semanticTokensProvider/range",
        "textDocument/semanticTokens/range",
        RANGE
    ),
    (
        "formatting",
        "/documentFormattingProvider",
        "textDocument/formatting",
        &["file", "options"]
    ),
    (
        "prepare_rename",
        "/renameProvider/prepareProvider",
        "textDocument/prepareRename",
        POINT
    ),
    (
        "rename",
        "/renameProvider",
        "textDocument/rename",
        &["file", "line", "column", "new_name"]
    ),
    (
        "code_actions",
        "/codeActionProvider",
        "textDocument/codeAction",
        &[
            "file",
            "line",
            "column",
            "end_line",
            "end_column",
            "context"
        ]
    ),
];

pub fn operation(args: &Value) -> Result<&'static Operation> {
    OPERATIONS
        .iter()
        .find(|op| Some(op.name) == args["operation"].as_str())
        .context("Unsupported operation")
}
impl Operation {
    pub fn supported(&self, caps: &Value) -> bool {
        self.provider.is_empty()
            || caps
                .pointer(self.provider)
                .is_some_and(|v| v == true || v.is_object())
    }
}
pub fn available(caps: &Value) -> Value {
    let mut entries = Vec::new();
    for op in OPERATIONS.iter().filter(|o| o.supported(caps)) {
        let mut entry = json!({"name":op.name,"arguments":op.args});
        if let Some(key) = op.provider.split('/').nth(1) {
            entry["provider"] = json!(key);
            entry["support"] = caps[key].clone();
        }
        entries.push(entry);
    }
    json!({"operations":entries})
}
pub fn schema() -> Value {
    let mut props = json!({"workspace":{"type":"string","description":"Cargo workspace or member directory"},
        "operation":{"type":"string","enum":OPERATIONS.iter().map(|o|o.name).collect::<Vec<_>>()},
        "file":{"type":"string","default":""},"query":{"type":"string","default":""},
        "new_name":{"type":"string"},"item":{"type":"object","description":"Original completion item including data"},
        "context":{"type":"object","description":"LSP CodeActionContext; defaults to empty diagnostics"},
        "options":{"type":"object","description":"LSP FormattingOptions; defaults to four spaces"}});
    for key in ["line", "column", "end_line", "end_column"] {
        props[key] = json!({"type":"integer","minimum":1,"description":"One-based UTF-16 position; range end is exclusive"});
        if !key.starts_with("end_") {
            props[key]["default"] = json!(1)
        }
    }
    json!({"type":"object","properties":props,"required":["workspace","operation"],"additionalProperties":false})
}
pub fn params(op: &Operation, a: &Value, uri: Option<&str>) -> Result<Value> {
    if op.name == "completion_resolve" {
        ensure!(a["item"].is_object(), "item must be a completion item");
        return Ok(a["item"].clone());
    }
    if op.name == "workspace_symbols" {
        return Ok(json!({"query":a["query"].as_str().unwrap_or("")}));
    }
    let mut p = json!({"textDocument":{"uri":uri.context("file required")?}});
    let position = |line: &str, col: &str, default: Option<u64>| -> Result<(u64, u64)> {
        let n = |k: &str| -> Result<u64> {
            let val = match a.get(k) {
                Some(v) => v.as_u64(),
                None => default,
            };
            val.filter(|v| (1..=0x8000_0000).contains(v))
                .map(|v| v - 1)
                .with_context(|| format!("{k} must be a positive LSP position"))
        };
        Ok((n(line)?, n(col)?))
    };
    let point = |(l, c)| json!({"line":l,"character":c});
    if op.args.contains(&"line") {
        let start = position("line", "column", Some(1))?;
        if op.args.contains(&"end_line") {
            let end = position("end_line", "end_column", None)?;
            ensure!(start <= end, "end precedes start");
            p["range"] = json!({"start":point(start),"end":point(end)});
        } else {
            p["position"] = point(start)
        }
    }
    match op.name {
        "references" => p["context"] = json!({"includeDeclaration":true}),
        "code_actions" => {
            p["context"] = a
                .get("context")
                .cloned()
                .unwrap_or(json!({"diagnostics":[]}))
        }
        "formatting" => {
            p["options"] = a
                .get("options")
                .cloned()
                .unwrap_or(json!({"tabSize":4,"insertSpaces":true}))
        }
        "rename" => {
            p["newName"] = json!(
                a["new_name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("new_name required")?
            )
        }
        _ => {}
    }
    Ok(p)
}
pub fn validate(a: &Value) -> Result<()> {
    let schema = schema();
    for (key, value) in a.as_object().context("arguments must be an object")? {
        let valid = match schema["properties"][key]["type"].as_str() {
            Some("string") => value.is_string(),
            Some("integer") => value
                .as_u64()
                .is_some_and(|n| (1..=0x8000_0000).contains(&n)),
            Some("object") => value.is_object(),
            _ => bail!("unknown argument {key}"),
        };
        ensure!(valid, "invalid type for {key}");
    }
    let op = operation(a)?;
    ensure!(
        a["workspace"].as_str().is_some_and(|s| !s.is_empty()),
        "workspace required"
    );
    if !op.method.is_empty() {
        let file = a["file"].as_str().filter(|s| !s.is_empty());
        params(op, a, file)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_and_discovery_obey_nested_flags() {
        let caps = json!({"hoverProvider":false,"definitionProvider":true,"renameProvider":true,
            "semanticTokensProvider":{"full":{"delta":true},"range":false},
            "completionProvider":{"resolveProvider":false},"unknownFutureProvider":{}});
        let list = available(&caps);
        let names: Vec<_> = list["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "operations",
                "capabilities",
                "status",
                "definition",
                "completion",
                "semantic_tokens",
                "rename"
            ]
        );
        for op in OPERATIONS {
            assert_eq!(op.supported(&caps), names.contains(&op.name));
        }
    }
    #[test]
    fn range_is_one_based_with_exclusive_end() {
        let a = json!({"operation":"inlay_hints","line":2,"column":3,"end_line":2,"end_column":5});
        let op = operation(&a).unwrap();
        assert_eq!(
            params(op, &a, Some("file:///lib.rs")).unwrap()["range"],
            json!({"start":{"line":1,"character":2},"end":{"line":1,"character":4}})
        );
        let mut bad = a;
        bad["end_column"] = json!(1);
        assert!(params(op, &bad, Some("file:///lib.rs")).is_err());
    }
}
