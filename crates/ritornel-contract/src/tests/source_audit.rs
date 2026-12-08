use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;
use syn::ext::IdentExt;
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

fn to_camel_case(ident: &str) -> String {
    let mut words = ident.trim_start_matches("r#").split('_');
    let mut wire = words.next().unwrap().to_owned();
    for word in words {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            wire.push(first.to_ascii_uppercase());
            wire.push_str(chars.as_str());
        }
    }
    wire
}

fn type_ident(ty: &syn::Type) -> Option<&syn::Ident> {
    let syn::Type::Path(path) = ty else {
        return None;
    };
    Some(&path.path.segments.last()?.ident)
}

fn wrapped_inner<'a>(ty: &'a syn::Type, outer: &str) -> Option<&'a syn::Type> {
    let syn::Type::Path(path) = ty else {
        return None;
    };
    let last = path.path.segments.last()?;
    if last.ident != outer {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    let syn::GenericArgument::Type(inner) = args.args.first()? else {
        return None;
    };
    Some(inner)
}

fn is_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .meta
                .require_list()
                .is_ok_and(|list| list.tokens.to_string() == "test")
    })
}

fn derives_serde(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("derive")
            && attr.meta.require_list().is_ok_and(|list| {
                let text = list.tokens.to_string();
                text.contains("Serialize") || text.contains("Deserialize")
            })
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TsOptional {
    Required,
    Optional,
    Nullable,
}

/// Read ts-rs flags as seen by the test build, including field overrides.
fn ts_optional(attrs: &[syn::Attribute], flag: &str) -> Option<TsOptional> {
    fn read(meta: &syn::Meta, flag: &str) -> Option<TsOptional> {
        let list = meta.require_list().ok().filter(|m| m.path.is_ident("ts"))?;
        let mut enabled = None;
        list.parse_nested_meta(|m| {
            if m.path.is_ident(flag) {
                let value = if m.input.peek(syn::Token![=]) {
                    Some(m.value()?.call(syn::Ident::parse_any)?.to_string())
                } else {
                    None
                };
                enabled = Some(match value.as_deref() {
                    None => TsOptional::Optional,
                    Some("nullable") => TsOptional::Nullable,
                    Some("false") => TsOptional::Required,
                    Some(other) => panic!("unknown ts({flag} = {other})"),
                });
                Ok(())
            } else {
                skip_meta_value(&m)
            }
        })
        .unwrap();
        enabled
    }

    attrs.iter().find_map(|attr| {
        if !attr.path().is_ident("cfg_attr") {
            return read(&attr.meta, flag);
        }
        let args = attr
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .unwrap();
        let mut args = args.iter();
        if args.next()?.path().is_ident("test") {
            args.find_map(|meta| read(meta, flag))
        } else {
            None
        }
    })
}

#[derive(Default)]
struct OptionalFieldsAudit {
    errors: Vec<String>,
    mixed: BTreeSet<String>,
}

impl OptionalFieldsAudit {
    fn check(&mut self, owner: &str, fields: &syn::Fields, container: TsOptional) {
        let mut omitted = false;
        let mut nullable = false;
        for (index, field) in fields.iter().enumerate() {
            let option = wrapped_inner(&field.ty, "Option").is_some();
            let (_, skip) = serde_default_and_skip(&field.attrs);
            let skips_none = skip.as_deref() == Some("Option::is_none");
            omitted |= option && skips_none;
            nullable |= option && !skips_none;

            let inherited = if option {
                container
            } else {
                TsOptional::Required
            };
            let optional = ts_optional(&field.attrs, "optional").unwrap_or(inherited);
            // The handoff load request accepts an explicit null snapshot.
            let nullable_input = owner == "LinkHandoffParams::Load"
                && field.ident.as_ref().is_some_and(|id| id == "snapshot");
            let error = if inherited != TsOptional::Required && !skips_none {
                "optional_fields requires skip_serializing_if = \"Option::is_none\""
            } else if skip.is_some() && optional == TsOptional::Required {
                "skipped field must be optional in TypeScript"
            } else if skips_none && optional == TsOptional::Nullable && !nullable_input {
                "omitted Option must drop null from its TypeScript type"
            } else if option && skip.is_none() && optional != TsOptional::Required {
                "always-present Option must be required in TypeScript"
            } else {
                continue;
            };
            let name = field
                .ident
                .as_ref()
                .map_or_else(|| index.to_string(), ToString::to_string);
            self.errors.push(format!("{owner}.{name}: {error}"));
        }
        if omitted && nullable {
            self.mixed.insert(owner.to_owned());
        }
    }
}

impl<'ast> Visit<'ast> for OptionalFieldsAudit {
    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        let optional = ts_optional(&item.attrs, "optional_fields").unwrap_or(TsOptional::Required);
        self.check(&item.ident.to_string(), &item.fields, optional);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        let optional = ts_optional(&item.attrs, "optional_fields").unwrap_or(TsOptional::Required);
        for variant in &item.variants {
            let owner = format!("{}::{}", item.ident, variant.ident);
            let optional = ts_optional(&variant.attrs, "optional_fields").unwrap_or(optional);
            self.check(&owner, &variant.fields, optional);
        }
    }
}

#[test]
fn a_field_serde_leaves_out_is_marked_optional_for_typescript() {
    let mut audit = OptionalFieldsAudit::default();
    for path in rust_sources() {
        // Local discovery files and test fixtures are outside the wire contract.
        if path.file_name().is_some_and(|name| name == "local.rs")
            || path.components().any(|c| c.as_os_str() == "tests")
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        audit.visit_file(&syn::parse_file(&text).unwrap());
    }
    assert!(audit.errors.is_empty(), "{}", audit.errors.join("\n"));
    // These containers need per-field annotations because some keys carry null.
    let mixed = [
        "DeviceSettings",      // coverPx, reserveBytes, limitBytes and remindAfterDays
        "DeviceTrackRow",      // title and artist
        "DeviceGroupRow",      // title and artist
        "DeviceMusicTrackRow", // title and artist
        "DeviceMusicGroupRow", // title and artist
    ];
    assert_eq!(audit.mixed, mixed.map(str::to_owned).into());
}

#[test]
fn optional_fields_rejects_always_present_options() {
    let file = syn::parse_quote! {
        #[cfg_attr(test, ts(optional_fields))]
        struct Row { title: Option<String> }

        #[cfg_attr(test, ts(optional_fields))]
        enum Event { Update { name: Option<String> } }

        enum Reply {
            #[cfg_attr(test, ts(optional_fields))]
            Found { key: std::option::Option<u64> },
            Missing { key: Option<u64> },
        }
    };
    let mut audit = OptionalFieldsAudit::default();
    audit.visit_file(&file);
    let reason = "optional_fields requires skip_serializing_if = \"Option::is_none\"";
    assert_eq!(
        audit.errors,
        ["Row.title", "Event::Update.name", "Reply::Found.key"].map(|f| format!("{f}: {reason}"))
    );
}

#[derive(Default)]
struct PatchAndSecretAudit {
    patch_paths: BTreeSet<String>,
    bad_patch_attrs: Vec<String>,
    nested_optionals: Vec<String>,
    raw_secret_fields: Vec<String>,
    /// Fields named `type` on the wire, the name kept for enum tags.
    type_fields: Vec<String>,
}

fn skip_meta_value(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<()> {
    if meta.input.peek(syn::Token![=]) {
        let _: syn::Expr = meta.value()?.parse()?;
    } else if meta.input.peek(syn::token::Paren) {
        meta.parse_nested_meta(|nested| skip_meta_value(&nested))?;
    }
    Ok(())
}

fn serde_has_flatten(attrs: &[syn::Attribute]) -> bool {
    let mut found = false;
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("flatten") {
                found = true;
            }
            skip_meta_value(&meta)
        })
        .unwrap();
    }
    found
}

fn serde_default_and_skip(attrs: &[syn::Attribute]) -> (bool, Option<String>) {
    let mut has_default = false;
    let mut skip = None;
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("default") {
                has_default = true;
                skip_meta_value(&meta)?;
            } else if meta.path.is_ident("skip_serializing_if") {
                let value: syn::LitStr = meta.value()?.parse()?;
                skip = Some(value.value());
            } else {
                skip_meta_value(&meta)?;
            }
            Ok(())
        })
        .unwrap();
    }
    (has_default, skip)
}

#[derive(Default)]
struct Directional {
    serialize: Option<String>,
    deserialize: Option<String>,
}

fn serde_rename_all(attrs: &[syn::Attribute]) -> Directional {
    let mut found = Directional::default();
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                if meta.input.peek(syn::Token![=]) {
                    let value: syn::LitStr = meta.value()?.parse()?;
                    found.serialize = Some(value.value());
                    found.deserialize = Some(value.value());
                } else if meta.input.peek(syn::token::Paren) {
                    meta.parse_nested_meta(|nested| {
                        if nested.path.is_ident("serialize") {
                            let value: syn::LitStr = nested.value()?.parse()?;
                            found.serialize = Some(value.value());
                        } else if nested.path.is_ident("deserialize") {
                            let value: syn::LitStr = nested.value()?.parse()?;
                            found.deserialize = Some(value.value());
                        } else {
                            skip_meta_value(&nested)?;
                        }
                        Ok(())
                    })?;
                }
            } else {
                skip_meta_value(&meta)?;
            }
            Ok(())
        })
        .unwrap();
    }
    found
}

#[derive(Default)]
struct DirectionalField {
    serialize: Vec<String>,
    deserialize: Vec<String>,
}

fn serde_field_renames_and_aliases(attrs: &[syn::Attribute]) -> (DirectionalField, Vec<String>) {
    let mut renames = DirectionalField::default();
    let mut aliases = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                if meta.input.peek(syn::Token![=]) {
                    let value: syn::LitStr = meta.value()?.parse()?;
                    let text = value.value();
                    renames.serialize.push(text.clone());
                    renames.deserialize.push(text);
                } else if meta.input.peek(syn::token::Paren) {
                    meta.parse_nested_meta(|nested| {
                        if nested.path.is_ident("serialize") {
                            let value: syn::LitStr = nested.value()?.parse()?;
                            renames.serialize.push(value.value());
                        } else if nested.path.is_ident("deserialize") {
                            let value: syn::LitStr = nested.value()?.parse()?;
                            renames.deserialize.push(value.value());
                        } else {
                            skip_meta_value(&nested)?;
                        }
                        Ok(())
                    })?;
                }
            } else if meta.path.is_ident("alias") {
                let value: syn::LitStr = meta.value()?.parse()?;
                aliases.push(value.value());
            } else {
                skip_meta_value(&meta)?;
            }
            Ok(())
        })
        .unwrap();
    }
    (renames, aliases)
}

fn apply_rename_rule(ident: &str, rule: Option<&str>) -> String {
    match rule {
        None | Some("snake_case") => ident.to_owned(),
        Some("camelCase") => to_camel_case(ident),
        Some(other) => panic!("unsupported serde rename_all rule `{other}` in source_audit"),
    }
}

fn effective_wire_names(field: &syn::Field, rename_all: &Directional) -> Vec<String> {
    let (renames, aliases) = serde_field_renames_and_aliases(&field.attrs);
    let raw = field.ident.as_ref().unwrap().to_string();
    let ident = raw.trim_start_matches("r#");
    let mut names = Vec::new();
    let mut push_unique = |name: String| {
        if !names.contains(&name) {
            names.push(name);
        }
    };
    if renames.serialize.is_empty() {
        push_unique(apply_rename_rule(ident, rename_all.serialize.as_deref()));
    } else {
        for name in renames.serialize {
            push_unique(name);
        }
    }
    if renames.deserialize.is_empty() {
        push_unique(apply_rename_rule(ident, rename_all.deserialize.as_deref()));
    } else {
        for name in renames.deserialize {
            push_unique(name);
        }
    }
    for alias in aliases {
        push_unique(alias);
    }
    names
}

impl PatchAndSecretAudit {
    fn visit_fields(
        &mut self,
        owner: &syn::Ident,
        variant_name: Option<&syn::Ident>,
        fields: &syn::Fields,
        serde_type: bool,
        rename_all: &Directional,
    ) {
        for field in fields {
            let Some(ident) = field.ident.as_ref() else {
                continue;
            };
            let name = ident.to_string();
            if wrapped_inner(&field.ty, "Option")
                .and_then(|inner| wrapped_inner(inner, "Option"))
                .is_some()
            {
                self.nested_optionals.push(format!("{owner}::{name}"));
            }
            if wrapped_inner(&field.ty, "Patch").is_some() {
                let wire = to_camel_case(&name);
                self.patch_paths
                    .insert(format!("/$defs/toServer/$defs/{owner}/properties/{wire}"));
                let (default, skip) = serde_default_and_skip(&field.attrs);
                if !default || skip.as_deref() != Some("Patch::is_omit") {
                    self.bad_patch_attrs.push(format!("{owner}::{name}"));
                }
            }
            if serde_type {
                let wire_names = effective_wire_names(field, rename_all);
                if wire_names.iter().any(|wire| wire == "type") {
                    self.type_fields.push(format!("{owner}::{name}"));
                }
                let mut candidates = vec![name.trim_start_matches("r#").to_ascii_lowercase()];
                for wire in wire_names {
                    candidates.push(wire.to_ascii_lowercase());
                }
                let is_invite_link = candidates.iter().any(|c| c == "link")
                    && (owner == "LinkInvite"
                        || (owner == "LinkManageParams"
                            && variant_name.is_some_and(|v| v == "Join")));
                let is_secret_name = is_invite_link
                    || candidates.iter().any(|lower| {
                        lower != "token_role"
                            && lower != "tokenrole"
                            && (lower.contains("token")
                                || lower.contains("secret")
                                || lower.contains("password")
                                || lower.contains("ticket")
                                || lower.contains("approval_url")
                                || lower.contains("approvalurl"))
                    });
                if is_secret_name {
                    let unwrapped = wrapped_inner(&field.ty, "Option").unwrap_or(&field.ty);
                    let wrapped_secret = type_ident(unwrapped)
                        .is_some_and(|id| id == "SecretString" || id == "SecretUrl");
                    if !wrapped_secret {
                        self.raw_secret_fields.push(format!("{owner}::{name}"));
                    }
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for PatchAndSecretAudit {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        syn::visit::visit_item_mod(self, item);
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        let serde_type = derives_serde(&item.attrs);
        let rename_all = if serde_type {
            serde_rename_all(&item.attrs)
        } else {
            Directional::default()
        };
        self.visit_fields(&item.ident, None, &item.fields, serde_type, &rename_all);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        let serde_type = derives_serde(&item.attrs);
        let rename_all = if serde_type {
            serde_rename_all(&item.attrs)
        } else {
            Directional::default()
        };
        for variant in &item.variants {
            self.visit_fields(
                &item.ident,
                Some(&variant.ident),
                &variant.fields,
                serde_type,
                &rename_all,
            );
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
fn exactly_the_patch_fields_have_patch_schemas_and_zero_nested_optionals() {
    let mut audit = PatchAndSecretAudit::default();
    for path in rust_sources() {
        let source = std::fs::read_to_string(&path).unwrap();
        let file = syn::parse_file(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        audit.visit_file(&file);
    }
    assert!(
        audit.nested_optionals.is_empty(),
        "use Patch<T> instead of Option<Option<T>>: {:?}",
        audit.nested_optionals
    );
    assert!(
        audit.bad_patch_attrs.is_empty(),
        "every Patch<T> field must carry #[serde(default, skip_serializing_if = \"Patch::is_omit\")]: {:?}",
        audit.bad_patch_attrs
    );
    assert!(
        audit.raw_secret_fields.is_empty(),
        "secret wire fields must use SecretString or SecretUrl: {:?}",
        audit.raw_secret_fields
    );
    assert!(
        audit.type_fields.is_empty(),
        "`type` is kept for enum tags, and no field is named it: {:?}",
        audit.type_fields
    );
    assert!(!audit.patch_paths.is_empty(), "no Patch<T> fields found");
    let mut annotated = BTreeSet::new();
    patch_paths(&super::document(false), "", &mut annotated);
    assert_eq!(annotated, audit.patch_paths);

    // Negative check: a Patch<T> field missing #[serde(default)] is caught by the audit.
    let bad = syn::parse_file(
        r#"
        #[derive(Serialize, Deserialize)]
        struct Bad {
            #[serde(skip_serializing_if = "Patch::is_omit")]
            icon_key: Patch<String>,
        }
        "#,
    )
    .unwrap();
    let mut neg = PatchAndSecretAudit::default();
    neg.visit_file(&bad);
    assert_eq!(neg.bad_patch_attrs, vec!["Bad::icon_key"]);

    // Negative check: a field named `type` on the wire, by its own name or a
    // rename, in a struct or a variant, is caught too.
    let typed = syn::parse_file(
        r#"
        #[derive(Serialize, Deserialize)]
        struct Own {
            r#type: String,
        }
        #[derive(Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Renamed {
            #[serde(rename = "type")]
            kind: String,
            type_name: String,
        }
        #[derive(Serialize, Deserialize)]
        #[serde(tag = "type")]
        enum Tagged {
            One { r#type: String },
        }
        "#,
    )
    .unwrap();
    let mut neg = PatchAndSecretAudit::default();
    neg.visit_file(&typed);
    assert_eq!(
        neg.type_fields,
        vec!["Own::r#type", "Renamed::kind", "Tagged::r#type"]
    );
}

fn collect_secret_properties(ty_name: &str, node: &Value, found: &mut BTreeSet<(String, String)>) {
    match node {
        Value::Object(map) => {
            if let Some(props) = map.get("properties").and_then(Value::as_object) {
                for (prop, child) in props {
                    let lower = prop.to_ascii_lowercase();
                    if lower.contains("token")
                        || lower.contains("secret")
                        || lower.contains("password")
                        || lower.contains("ticket")
                        || lower.contains("approvalurl")
                    {
                        found.insert((ty_name.to_owned(), prop.clone()));
                    }
                    collect_secret_properties(ty_name, child, found);
                }
            }
            for (key, child) in map {
                if key != "properties" {
                    collect_secret_properties(ty_name, child, found);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_secret_properties(ty_name, item, found);
            }
        }
        _ => {}
    }
}

#[test]
fn wire_secret_field_names_stay_within_audited_auth_types() {
    let doc = super::document(false);
    let allowed: BTreeSet<(String, String)> = [
        ("Descriptor", "tokenRole"),
        ("LinkGranted", "token"),
        ("LinkRenewed", "token"),
        ("LinkRequest", "secret"),
        ("MediaToken", "token"),
        ("SatelliteStatus", "tokenRole"),
        ("SignInStarted", "approvalUrl"),
        ("SocketTicket", "ticket"),
    ]
    .into_iter()
    .map(|(ty, prop)| (ty.to_owned(), prop.to_owned()))
    .collect();
    let mut found = BTreeSet::new();
    for side in doc["$defs"].as_object().unwrap().values() {
        for (ty_name, def) in side["$defs"].as_object().unwrap() {
            collect_secret_properties(ty_name, def, &mut found);
        }
    }
    assert_eq!(
        found, allowed,
        "unaudited or missing secret-like wire fields"
    );
}

#[test]
fn capabilities_and_routes_constants_match_rust_modules() {
    let lib_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
    let file = syn::parse_file(&std::fs::read_to_string(&lib_path).unwrap()).unwrap();
    let mod_consts = |mod_name: &str| -> BTreeSet<String> {
        let mut values = BTreeSet::new();
        for item in &file.items {
            if let syn::Item::Mod(module) = item
                && module.ident == mod_name
                && let Some((_, items)) = &module.content
            {
                for inner in items {
                    if let syn::Item::Const(constant) = inner
                        && let syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(lit),
                            ..
                        }) = &*constant.expr
                    {
                        values.insert(lit.value());
                    }
                }
            }
        }
        values
    };
    let rust_caps = mod_consts("capability");
    let ts_caps: BTreeSet<String> = crate::typescript::CAPABILITIES
        .iter()
        .map(|(_, v)| (*v).to_owned())
        .collect();
    let enum_caps: BTreeSet<String> = crate::Capability::ALL
        .iter()
        .map(|c| c.as_str().to_owned())
        .collect();
    assert_eq!(rust_caps, ts_caps, "capability constants diverged from TS");
    assert_eq!(
        rust_caps, enum_caps,
        "Capability::ALL diverged from capability constants"
    );

    let rust_routes = mod_consts("route");
    let ts_routes: BTreeSet<String> = crate::typescript::ROUTES
        .iter()
        .map(|(_, v)| (*v).to_owned())
        .collect();
    assert_eq!(rust_routes, ts_routes, "route constants diverged from TS");
}

fn receipt_wire_fields() -> BTreeSet<String> {
    let schema = serde_json::to_value(schemars::schema_for!(crate::Receipt)).unwrap();
    schema["properties"]
        .as_object()
        .expect("Receipt schema must define object properties")
        .keys()
        .cloned()
        .collect()
}

fn receipt_collision_errors(
    file: &syn::File,
    receipt_fields: &BTreeSet<String>,
) -> (usize, Vec<String>) {
    let mut checked = 0;
    let mut errors = Vec::new();
    for item in &file.items {
        let syn::Item::Struct(st) = item else {
            continue;
        };
        if is_cfg_test(&st.attrs) || !derives_serde(&st.attrs) {
            continue;
        }
        let syn::Fields::Named(named) = &st.fields else {
            continue;
        };
        let receipt_field = named
            .named
            .iter()
            .find(|field| type_ident(&field.ty).is_some_and(|id| id == "Receipt"));
        let Some(receipt_field) = receipt_field else {
            continue;
        };
        if !serde_has_flatten(&receipt_field.attrs) {
            errors.push(format!(
                "{}.{} must carry #[serde(flatten)]",
                st.ident,
                receipt_field.ident.as_ref().unwrap()
            ));
            continue;
        }
        checked += 1;
        let rename_all = serde_rename_all(&st.attrs);
        for field in &named.named {
            if std::ptr::eq(field, receipt_field) {
                continue;
            }
            if serde_has_flatten(&field.attrs) {
                errors.push(format!(
                    "{}.{} uses #[serde(flatten)] alongside Receipt; flatten conflicts cannot be verified statically",
                    st.ident,
                    field.ident.as_ref().unwrap()
                ));
                continue;
            }
            for wire in effective_wire_names(field, &rename_all) {
                if receipt_fields.contains(&wire) {
                    errors.push(format!(
                        "{}.{} (wire `{wire}`) collides with flattened Receipt field `{wire}`",
                        st.ident,
                        field.ident.as_ref().unwrap()
                    ));
                }
            }
        }
    }
    (checked, errors)
}

#[test]
fn flattened_receipt_structs_never_collide_with_receipt_fields() {
    let receipt_fields = receipt_wire_fields();
    assert!(
        receipt_fields.contains("commandId") && receipt_fields.contains("status"),
        "unexpected Receipt schema fields: {receipt_fields:?}"
    );
    let mut checked = 0;
    let mut errors = Vec::new();
    for path in rust_sources() {
        let file = syn::parse_file(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let (count, mut file_errors) = receipt_collision_errors(&file, &receipt_fields);
        checked += count;
        errors.append(&mut file_errors);
    }
    assert!(
        errors.is_empty(),
        "flattened Receipt audit failed: {errors:?}"
    );
    assert!(
        checked >= 25,
        "expected at least 25 flattened-Receipt structs, found {checked}"
    );

    // Negative checks: rename after key=value attrs, directional rename/rename_all,
    // alias, second #[serde(flatten)], and non-flattened Receipt.
    let bad = syn::parse_file(
        r#"
        #[derive(Serialize, Deserialize)]
        #[serde(rename_all(serialize = "camelCase"))]
        struct RenamedCollision {
            #[serde(flatten)]
            pub receipt: Receipt,
            #[serde(default, skip_serializing_if = "Option::is_none", rename = "status")]
            pub link_status: Option<LinkStatus>,
            #[serde(rename(serialize = "libraryRevision"))]
            pub rev: u64,
            #[serde(rename(serialize = "outerStatus"))]
            pub status: Option<LinkStatus>,
            #[serde(rename(deserialize = "commandId", deserialize = "outerCommandId"))]
            pub repeated_de: String,
            pub command_id: Id,
            #[serde(alias = "status")]
            pub extra: String,
            #[serde(flatten)]
            pub nested: Other,
        }
        #[derive(Serialize, Deserialize)]
        struct NestedReceipt {
            pub receipt: Receipt,
        }
        "#,
    )
    .unwrap();
    let (_, neg_errors) = receipt_collision_errors(&bad, &receipt_fields);
    assert_eq!(neg_errors.len(), 8, "{neg_errors:?}");

    // Positive directional override: serialize-only rename overrides the
    // serialize-only `rename_all` without falsely colliding with `commandId`.
    let good = syn::parse_file(
        r#"
        #[derive(Serialize, Deserialize)]
        #[serde(rename_all(serialize = "camelCase"))]
        struct DirectionalOverrideOk {
            #[serde(flatten)]
            pub receipt: Receipt,
            #[serde(rename(serialize = "outerCommandId"))]
            pub command_id: Id,
        }
        "#,
    )
    .unwrap();
    let (_, pos_errors) = receipt_collision_errors(&good, &receipt_fields);
    assert!(pos_errors.is_empty(), "{pos_errors:?}");
}
