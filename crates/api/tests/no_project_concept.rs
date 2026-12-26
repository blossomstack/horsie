//! Spaces own exactly one workspace folder, so no wire type may name a project or a working dir.

use std::path::Path;

/// The Vertex provider's Google Cloud project shares the word; its doc comment says so.
const GCP_PROJECT_DOC: &str = "Google Cloud project";

fn is_banned(ident: &str) -> bool {
    let lower = ident.to_ascii_lowercase();
    lower.contains("project") || lower.contains("working_dir") || lower.contains("workingdir")
}

/// Every type and field name in a `.fl` source, with the doc comment just above it.
fn declared_names(source: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut doc = String::new();
    for line in source.lines() {
        let line = line.trim();
        if let Some(text) = line.strip_prefix("///") {
            doc.push_str(text);
            continue;
        }
        if line.starts_with("#[") || line.is_empty() {
            continue;
        }
        // `struct Name {`, `field: Type,`, and `Variant(Type),` all lead with the name.
        let decl = ["struct ", "union ", "enum "]
            .iter()
            .find_map(|kw| line.strip_prefix(kw))
            .unwrap_or(line);
        let name = decl
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or_default();
        if !name.is_empty() {
            out.push((name.to_string(), doc.clone()));
        }
        doc.clear();
    }
    out
}

#[test]
fn no_api_type_or_field_names_a_project_or_working_dir() {
    let api_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../api");
    let mut scanned = 0;
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&api_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("fl") {
            continue;
        }
        scanned += 1;
        let source = std::fs::read_to_string(&path).unwrap();
        for (name, doc) in declared_names(&source) {
            if is_banned(&name) && !doc.contains(GCP_PROJECT_DOC) {
                offenders.push(format!("{}: {name}", path.file_name().unwrap().to_string_lossy()));
            }
        }
    }
    assert!(scanned > 0, "no .fl files under {}", api_dir.display());
    assert!(offenders.is_empty(), "project concept still in the API: {offenders:?}");
}

#[test]
fn scanner_sees_fields_types_and_variants() {
    let names = declared_names(
        "struct ProjectThing {\n    working_dir: String,\n    /// Google Cloud project id.\n    project_id: Option<String>,\n}\nunion U {\n    Project(ProjectThing),\n}\n",
    );
    let banned: Vec<_> = names
        .iter()
        .filter(|(n, d)| is_banned(n) && !d.contains(GCP_PROJECT_DOC))
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(banned, ["ProjectThing", "working_dir", "Project"]);
}
