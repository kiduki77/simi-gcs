//! `cargo xtask gen`: the OpenAPI document `simi-gcs openapi` prints, split
//! per API prefix into `web/packages/<package>/openapi.json`, and
//! openapi-typescript's types for it in `src/index.ts` next to it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use serde_json::{Map, Value};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Every path prefix and the package its types go to. A path under none of
/// them fails `gen`, so the PR that mounts a new domain adds its row here.
const PACKAGES: &[(&str, &str)] = &[
    ("/api/assistant/v1/", "api-assistant"),
    ("/api/auth/v1/", "api-auth"),
    ("/api/catalog/v1/", "api-catalog"),
    ("/api/fleet/v1/", "api-fleet"),
    ("/api/gcs/v1/", "api-gcs"),
    ("/api/ops/v1/", "api-ops"),
    ("/api/platform/v1/", "api-platform"),
];

const SCHEMA_REF: &str = "#/components/schemas/";

pub fn run(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: cargo xtask gen");
        return ExitCode::from(2);
    }
    match generate() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("gen: {error}");
            ExitCode::FAILURE
        }
    }
}

fn generate() -> Result<()> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("xtask has no parent directory")?;
    let cli = repo.join("web/node_modules/openapi-typescript/bin/cli.js");
    if !cli.is_file() {
        return Err(format!("{} is missing; run `pnpm install` in web/", cli.display()).into());
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["run", "--quiet", "--package", "simi-gcs", "--", "openapi"])
        .current_dir(repo)
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Err(format!("simi-gcs openapi failed: {}", output.status).into());
    }
    let document: Value = serde_json::from_slice(&output.stdout)?;
    for (package, part) in split(&document)? {
        let dir = repo.join("web/packages").join(package);
        let json = dir.join("openapi.json");
        std::fs::write(&json, serde_json::to_string_pretty(&part)? + "\n")?;
        let status = Command::new("node")
            .arg(&cli)
            .arg(&json)
            // `type: object` with no properties, such as the error
            // envelope's `params`, is any object rather than an empty one.
            .arg("--empty-objects-unknown")
            .arg("--output")
            .arg(dir.join("src/index.ts"))
            .status()?;
        if !status.success() {
            return Err(
                format!("openapi-typescript failed on {}: {status}", json.display()).into(),
            );
        }
    }
    Ok(())
}

/// One document per package: its paths, and only the schemas they reach.
fn split(document: &Value) -> Result<Vec<(&'static str, Value)>> {
    let paths = document["paths"]
        .as_object()
        .ok_or("the document has no paths")?;
    let schemas = document["components"]["schemas"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut grouped: BTreeMap<&'static str, Map<String, Value>> = BTreeMap::new();
    for (path, item) in paths {
        let (_, package) = PACKAGES
            .iter()
            .find(|(prefix, _)| path.starts_with(prefix))
            .ok_or_else(|| {
                format!("{path} is under no prefix in PACKAGES (xtask/src/openapi.rs)")
            })?;
        grouped
            .entry(package)
            .or_default()
            .insert(path.clone(), item.clone());
    }
    Ok(grouped
        .into_iter()
        .map(|(package, paths)| {
            let mut part = document.clone();
            let paths = Value::Object(paths);
            let reached = reachable(&paths, &schemas);
            part["paths"] = paths;
            part["components"]["schemas"] = Value::Object(
                schemas
                    .iter()
                    .filter(|(name, _)| reached.contains(*name))
                    .map(|(name, schema)| (name.clone(), schema.clone()))
                    .collect(),
            );
            (package, part)
        })
        .collect())
}

fn reachable(from: &Value, schemas: &Map<String, Value>) -> BTreeSet<String> {
    let mut reached = BTreeSet::new();
    let mut pending = vec![from];
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(map) => {
                if let Some(name) = map
                    .get("$ref")
                    .and_then(Value::as_str)
                    .and_then(|r| r.strip_prefix(SCHEMA_REF))
                    && let Some((name, schema)) = schemas.get_key_value(name)
                    && reached.insert(name.clone())
                {
                    pending.push(schema);
                }
                pending.extend(map.values());
            }
            Value::Array(items) => pending.extend(items),
            _ => {}
        }
    }
    reached
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema_ref(name: &str) -> Value {
        json!({ "$ref": format!("{SCHEMA_REF}{name}") })
    }

    #[test]
    fn each_package_gets_its_paths_and_the_schemas_they_reach() {
        let document = json!({
            "openapi": "3.1.0",
            "paths": {
                "/api/auth/v1/me": { "get": { "responses": { "200": schema_ref("Me") } } },
                "/api/gcs/v1/openapi.json": { "get": { "responses": { "4XX": schema_ref("ErrorEnvelope") } } },
            },
            "components": {
                "schemas": {
                    "Me": { "properties": { "role": schema_ref("AccountRole") } },
                    "AccountRole": { "enum": ["admin"] },
                    "ErrorEnvelope": {},
                    "Unused": {},
                },
                "securitySchemes": { "session": {} },
            },
        });
        let parts: BTreeMap<_, _> = split(&document).unwrap().into_iter().collect();
        let names = |package: &str| -> Vec<String> {
            parts[package]["components"]["schemas"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        assert_eq!(names("api-auth"), ["AccountRole", "Me"]);
        assert_eq!(names("api-gcs"), ["ErrorEnvelope"]);
        assert!(parts["api-auth"]["paths"]["/api/gcs/v1/openapi.json"].is_null());
        assert!(parts["api-gcs"]["components"]["securitySchemes"]["session"].is_object());
    }

    #[test]
    fn a_path_under_no_prefix_fails() {
        let document = json!({ "paths": { "/api/nowhere/v1/things": {} } });
        let error = split(&document).unwrap_err().to_string();
        assert!(error.contains("/api/nowhere/v1/things"), "{error}");
    }
}
