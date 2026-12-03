use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;
use syn::visit::Visit;

fn rust_sources() -> Vec<PathBuf> {
    let mut folders = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    let mut files = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    files
}

/// Without `ts(optional)`, ts-rs lets a field that serde leaves out be
/// `null`, which it never is on the wire. Nothing but the source says which
/// fields serde leaves out, so this reads the source.
#[test]
fn a_field_serde_leaves_out_is_marked_optional_for_typescript() {
    let mut skipped = 0;
    for path in rust_sources() {
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines = text.lines().map(str::trim);
        while let Some(line) = lines.next() {
            if line.starts_with("#[serde(") && line.contains("skip_serializing_if") {
                skipped += 1;
                assert_eq!(
                    lines.next(),
                    Some("#[cfg_attr(test, ts(optional))]"),
                    "in {}, the line after `{line}`",
                    path.display()
                );
            }
        }
    }
    // `FreeDisk::data_bytes`, at least: the test is reading the source.
    assert!(skipped >= 1);
}

/// Read Rust syntax rather than matching type spellings in comments, function
/// returns or strings. Moving a field to another request changes its path.
#[derive(Default)]
struct ResetFields(BTreeSet<String>);

fn option_inner(ty: &syn::Type) -> Option<&syn::Type> {
    let syn::Type::Path(path) = ty else {
        return None;
    };
    let last = path.path.segments.last()?;
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    let syn::GenericArgument::Type(inner) = args.args.first()? else {
        return None;
    };
    (last.ident == "Option").then_some(inner)
}

impl ResetFields {
    fn collect(&mut self, owner: &syn::Ident, fields: &syn::Fields) {
        for field in fields {
            if option_inner(&field.ty).and_then(option_inner).is_some() {
                let name = field
                    .ident
                    .as_ref()
                    .expect("a reset field needs a wire name")
                    .to_string();
                let mut words = name.trim_start_matches("r#").split('_');
                let mut wire = words.next().unwrap().to_owned();
                for word in words {
                    let mut chars = word.chars();
                    if let Some(first) = chars.next() {
                        wire.push(first.to_ascii_uppercase());
                        wire.push_str(chars.as_str());
                    }
                }
                self.0
                    .insert(format!("/$defs/toServer/$defs/{owner}/properties/{wire}"));
            }
        }
    }
}

impl<'ast> Visit<'ast> for ResetFields {
    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        self.collect(&item.ident, &item.fields);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        for variant in &item.variants {
            self.collect(&item.ident, &variant.fields);
        }
    }
}

fn patch_paths(value: &Value, path: &str, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            if fields.get("x-ritornel-patch") == Some(&Value::Bool(true)) {
                found.insert(path.to_owned());
            }
            for (key, child) in fields {
                patch_paths(child, &format!("{path}/{key}"), found);
            }
        }
        Value::Array(values) => {
            for (i, child) in values.iter().enumerate() {
                patch_paths(child, &format!("{path}/{i}"), found);
            }
        }
        _ => {}
    }
}

#[test]
fn exactly_the_nested_optional_fields_have_patch_schemas() {
    let mut expected = ResetFields::default();
    for path in rust_sources() {
        let source = std::fs::read_to_string(&path).unwrap();
        let file = syn::parse_file(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        expected.visit_file(&file);
    }
    assert!(!expected.0.is_empty(), "no reset fields found");
    let mut annotated = BTreeSet::new();
    patch_paths(&super::document(false), "", &mut annotated);
    assert_eq!(annotated, expected.0);
}
