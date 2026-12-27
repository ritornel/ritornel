use std::collections::{BTreeMap, BTreeSet};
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

#[derive(Default)]
struct TsAttrs {
    optional: Option<TsOptional>,
    type_as: Option<syn::Type>,
    type_override: bool,
}

impl TsAttrs {
    fn read(&mut self, meta: &syn::Meta, flag: &str) {
        let syn::Meta::List(list) = meta else { return };
        if !list.path.is_ident("ts") {
            return;
        }
        let mut next = Self::default();
        list.parse_nested_meta(|m| {
            if m.path.is_ident(flag) {
                next.optional = Some(if m.input.peek(syn::Token![=]) {
                    match m.value()?.call(syn::Ident::parse_any)?.to_string().as_str() {
                        "nullable" => TsOptional::Nullable,
                        "false" => TsOptional::Required,
                        other => panic!("unknown ts({flag} = {other})"),
                    }
                } else {
                    TsOptional::Optional
                });
            } else if m.path.is_ident("as") {
                next.type_as = Some(m.value()?.parse::<syn::LitStr>()?.parse()?);
            } else {
                next.type_override |= m.path.is_ident("type");
                skip_meta_value(&m)?;
            }
            Ok(())
        })
        .unwrap();
        // ts-rs keeps the first type override. Across optional flags, nullable
        // survives a later bare flag, and an explicit false resets optionality.
        self.type_as = self.type_as.take().or(next.type_as);
        self.type_override |= next.type_override;
        if let Some(value) = next.optional {
            self.optional = Some(match (self.optional, value) {
                (Some(TsOptional::Nullable), TsOptional::Optional) => TsOptional::Nullable,
                (_, later) => later,
            });
        }
    }

    fn from_attrs(attrs: &[syn::Attribute], flag: &str) -> Self {
        let mut ts = Self::default();
        for attr in attrs {
            if attr.path().is_ident("cfg_attr") {
                let args = attr
                    .parse_args_with(
                        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                    )
                    .unwrap();
                let mut args = args.iter();
                if args.next().is_some_and(|m| m.path().is_ident("test")) {
                    for meta in args {
                        ts.read(meta, flag);
                    }
                }
            } else {
                ts.read(&attr.meta, flag);
            }
        }
        ts
    }
}

/// The plain `Option<T>` fields that may be left out and may be `null` too,
/// in TypeScript `ts(optional = nullable)`, each with why. Every other such
/// field is one or the other, so that leaving one out never stands for
/// `null`. A three-state `Patch<T>` field is apart from this rule.
const NULLABLE_INPUT: &[&str] = &[
    // A probe for a handoff's load names no snapshot, by `null` or not at all.
    "LinkHandoffParams::Load.snapshot",
];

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
            if is_cfg_test(&field.attrs) {
                continue;
            }
            let option = wrapped_inner(&field.ty, "Option").is_some();
            let (default, skip) = serde_default_and_skip(&field.attrs);
            let skips_none = skip.as_deref() == Some("Option::is_none");
            omitted |= option && skips_none;
            nullable |= option && !skips_none;

            let ts = TsAttrs::from_attrs(&field.attrs, "optional");
            let ty = match &ts.type_as {
                None | Some(syn::Type::Infer(_)) => &field.ty,
                Some(ty) => ty,
            };
            let inherited = if !ts.type_override && wrapped_inner(ty, "Option").is_some() {
                container
            } else {
                TsOptional::Required
            };
            let optional = ts.optional.unwrap_or(inherited);
            let name = field
                .ident
                .as_ref()
                .map_or_else(|| index.to_string(), ToString::to_string);
            let path = format!("{owner}.{name}");
            let error = if container != TsOptional::Required && option && !skips_none {
                "optional_fields requires skip_serializing_if = \"Option::is_none\""
            } else if skip.is_some() && optional == TsOptional::Required {
                "skipped field must be optional in TypeScript"
            } else if optional == TsOptional::Nullable && !NULLABLE_INPUT.contains(&&*path) {
                "only a field NULLABLE_INPUT names may be both left out and null"
            } else if option && skip.is_none() && optional != TsOptional::Required {
                "always-present Option must be required in TypeScript"
            } else if !option && optional != TsOptional::Required && !default && skip.is_none() {
                "optional TypeScript field needs a serde default or skip_serializing_if"
            } else {
                continue;
            };
            self.errors.push(format!("{path}: {error}"));
        }
        if omitted && nullable {
            self.mixed.insert(owner.to_owned());
        }
    }
}

impl<'ast> Visit<'ast> for OptionalFieldsAudit {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        let optional = TsAttrs::from_attrs(&item.attrs, "optional_fields")
            .optional
            .unwrap_or(TsOptional::Required);
        self.check(&item.ident.to_string(), &item.fields, optional);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        let optional = TsAttrs::from_attrs(&item.attrs, "optional_fields")
            .optional
            .unwrap_or(TsOptional::Required);
        for variant in &item.variants {
            if is_cfg_test(&variant.attrs) {
                continue;
            }
            let owner = format!("{}::{}", item.ident, variant.ident);
            let optional = TsAttrs::from_attrs(&variant.attrs, "optional_fields")
                .optional
                .unwrap_or(optional);
            self.check(&owner, &variant.fields, optional);
        }
    }
}

#[test]
fn omitted_wire_fields_are_optional_in_typescript() {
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
    // No type leaves out one `None` and writes another as `null`.
    assert!(audit.mixed.is_empty(), "{:?}", audit.mixed);
}

#[test]
fn optional_fields_rejects_always_present_options() {
    let errors = optional_field_errors(syn::parse_quote! {
        #[cfg_attr(test, ts(optional_fields))]
        struct Row { title: Option<String> }

        #[cfg_attr(test, ts(optional_fields))]
        enum Event { Update { name: Option<String> } }

        enum Reply {
            #[cfg_attr(test, ts(optional_fields))]
            Found { key: std::option::Option<u64> },
            Missing { key: Option<u64> },
        }
    });
    let reason = "optional_fields requires skip_serializing_if = \"Option::is_none\"";
    assert_eq!(
        errors,
        ["Row.title", "Event::Update.name", "Reply::Found.key"].map(|f| format!("{f}: {reason}"))
    );
}

fn optional_field_errors(file: syn::File) -> Vec<String> {
    let mut audit = OptionalFieldsAudit::default();
    audit.visit_file(&file);
    audit.errors
}

#[test]
fn field_type_overrides_change_optional_fields_inheritance() {
    let errors = optional_field_errors(syn::parse_quote! {
        #[ts(optional_fields)]
        struct Row {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(type = "number")]
            count: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(type = "string", optional)]
            name: Option<String>,

            #[ts(as = "std::option::Option<bool>")]
            flag: bool,
            #[serde(default)]
            #[ts(as = "Option<u64>")]
            offset: u64,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            #[ts(as = "Option<bool>")]
            fixed: bool,
        }
    });
    assert_eq!(
        errors,
        [
            "Row.count: skipped field must be optional in TypeScript",
            "Row.flag: optional TypeScript field needs a serde default or skip_serializing_if",
        ]
    );
}

#[test]
fn nullable_optional_is_refused_outside_its_list() {
    let errors = optional_field_errors(syn::parse_quote! {
        struct RatingSetParams {
            #[cfg_attr(test, ts(optional = nullable))]
            rating: Option<u32>,
        }
        enum LinkHandoffParams {
            Load {
                #[serde(default, skip_serializing_if = "Option::is_none")]
                #[cfg_attr(test, ts(optional = nullable))]
                snapshot: Option<HandoffSnapshot>,
            },
        }
    });
    let reason = "only a field NULLABLE_INPUT names may be both left out and null";
    assert_eq!(errors, [format!("RatingSetParams.rating: {reason}")]);
}

#[test]
fn repeated_ts_attributes_merge_in_source_order() {
    let errors = optional_field_errors(syn::parse_quote! {
        struct Row {
            #[serde(skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            #[cfg_attr(test, ts(optional = false))]
            disabled: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            #[cfg_attr(test, ts(optional), ts(optional = nullable))]
            nullable_last: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            #[ts(optional = nullable)]
            #[ts(optional)]
            nullable_first: Option<String>,
        }
    });
    assert_eq!(
        errors,
        [
            "Row.disabled: skipped field must be optional in TypeScript",
            "Row.nullable_last: only a field NULLABLE_INPUT names may be both left out and null",
            "Row.nullable_first: only a field NULLABLE_INPUT names may be both left out and null",
        ]
    );
}

#[test]
fn field_presence_matches_serde_across_variant_overrides() {
    let errors = optional_field_errors(syn::parse_quote! {
        #[ts(optional_fields = nullable)]
        enum Event {
            Set {
                #[serde(skip_serializing_if = "Option::is_none")]
                name: Option<String>,
                #[ts(optional = false)]
                plain: Option<String>,
            },
            #[ts(optional_fields = false)]
            Other {
                plain: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                skipped: Option<String>,
                #[ts(optional)]
                required: Option<String>,
            },
        }
        #[cfg(test)]
        mod fixtures {
            struct Row { #[ts(optional)] value: Option<String> }
        }
        #[cfg(test)]
        struct Fixture { #[ts(optional)] value: Option<String> }
    });
    assert_eq!(
        errors,
        [
            "Event::Set.name: only a field NULLABLE_INPUT names may be both left out and null",
            "Event::Set.plain: optional_fields requires skip_serializing_if = \"Option::is_none\"",
            "Event::Other.skipped: skipped field must be optional in TypeScript",
            "Event::Other.required: always-present Option must be required in TypeScript",
        ]
    );
}

/// `text` without its comments.
fn uncommented(text: &str) -> String {
    let mut code = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("/*") {
        code.push_str(&rest[..at]);
        rest = rest[at..].split_once("*/").map_or("", |(_, after)| after);
    }
    code.push_str(rest);
    let lines = code
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"));
    lines.collect::<Vec<_>>().join("\n")
}

/// The parts of TypeScript `text` between each `separator` outside brackets
/// and strings.
fn split_outside(text: &str, separator: char) -> Vec<&str> {
    let (mut depth, mut quote, mut start, mut parts) = (0, None, 0, Vec::new());
    for (at, c) in text.char_indices() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '`') => quote = Some(c),
            (None, '{' | '(' | '[' | '<') => depth += 1,
            (None, '}' | ')' | ']' | '>') => depth -= 1,
            (None, _) if c == separator && depth == 0 => {
                parts.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// What uncommented `typescript` declares the type `name` as. A generic
/// type is declared once, whatever it is given: `Page<TrackRow>` is `Page`.
fn declared<'a>(typescript: &'a str, name: &str) -> Option<&'a str> {
    let name = name.split('<').next()?.trim();
    let rest = match typescript.split_once(&format!("\nexport type {name} = ")) {
        Some((_, rest)) => rest,
        None => {
            typescript
                .split_once(&format!("\nexport type {name}<"))?
                .1
                .split_once("> = ")?
                .1
        }
    };
    Some(rest.split_once(";\n")?.0)
}

/// Each alternative of a TypeScript type, with an intersection of unions
/// spread out: `A & (B | C)` is `A & B` and `A & C`.
fn ts_alternatives(text: &str) -> Vec<String> {
    let mut all = Vec::new();
    for alternative in split_outside(text, '|') {
        let mut spread = vec![String::new()];
        for part in split_outside(alternative, '&').into_iter().map(str::trim) {
            let parts = match part.strip_prefix('(').and_then(|p| p.strip_suffix(')')) {
                Some(union) => ts_alternatives(union),
                None => vec![part.to_owned()],
            };
            let product = spread
                .iter()
                .flat_map(|so_far| parts.iter().map(move |part| format!("{so_far} & {part}")));
            spread = product.collect();
        }
        all.extend(spread);
    }
    all
}

/// A member of one alternative of a type: whether it is required, and the
/// word it holds when that is all it may hold, as a tag does.
#[derive(Clone)]
struct Member {
    required: bool,
    tag: Option<String>,
}

type Members = BTreeMap<String, Member>;

/// The members of one alternative of a TypeScript type: those of each
/// object in it, and of each type it is intersected with by name.
fn ts_members(typescript: &str, alternative: &str) -> Members {
    let mut members = Members::new();
    for part in split_outside(alternative, '&').into_iter().map(str::trim) {
        if let Some(object) = part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
            for member in split_outside(object, ',') {
                let Some((key, value)) = member.split_once(':') else {
                    continue;
                };
                let key = key.trim();
                if !key.starts_with('[') {
                    let (key, optional) = key.strip_suffix('?').map_or((key, false), |k| (k, true));
                    let value = value.trim();
                    let tag = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
                    let tag = tag.map(str::to_owned);
                    let member = Member {
                        required: !optional,
                        tag,
                    };
                    members.insert(key.trim_matches('"').to_owned(), member);
                }
            }
        } else if let Some(named) = declared(typescript, part) {
            members.extend(ts_members(typescript, named));
        }
    }
    members
}

/// The properties of one alternative of a schema, with those of the schemas
/// it is made of.
fn schema_members(document: &Value, schema: &Value, members: &mut Members) {
    if let Some(reference) = schema["$ref"].as_str() {
        let pointer = reference.trim_start_matches('#');
        let referred = document.pointer(pointer);
        let referred = referred.unwrap_or_else(|| panic!("unresolved $ref: {reference}"));
        schema_members(document, referred, members);
    }
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    let properties = schema["properties"].as_object().into_iter().flatten();
    for (property, value) in properties {
        let required = required.contains(&property.as_str().into());
        let tag = value["const"].as_str().map(str::to_owned);
        members.insert(property.clone(), Member { required, tag });
    }
    for part in schema["allOf"].as_array().into_iter().flatten() {
        schema_members(document, part, members);
    }
}

/// Each member whose presence `contract.ts` states otherwise than the
/// schema, alternative by alternative, an alternative matched by its tags
/// where it has them. A type the server writes is typed as it writes it,
/// though it is also read: a member always written is required. A type only
/// read is typed as serde reads it: a member serde may do without is
/// optional.
fn presence_errors(document: &Value, typescript: &str) -> Vec<String> {
    let typescript = format!("{}\n", uncommented(&format!("\n{typescript}")));
    let defs = |side| document["$defs"][side]["$defs"].as_object().unwrap();
    let (written, read) = (defs("fromServer"), defs("toServer"));
    let mut errors = Vec::new();
    for (name, schema) in written
        .iter()
        .chain(read.iter().filter(|(n, _)| !written.contains_key(*n)))
    {
        // A generic type's instances, `Page_of_TrackRow`, share its one
        // declaration.
        let generic = name.split("_of_").next().unwrap();
        let declaration = declared(&typescript, generic)
            .unwrap_or_else(|| panic!("contract.ts declares no {name}"));
        let alternatives: Vec<_> = ["oneOf", "anyOf"]
            .iter()
            .find_map(|key| schema[key].as_array())
            .map_or_else(|| vec![schema], |all| all.iter().collect());
        // Members beside a `oneOf` are in each of its alternatives.
        let mut shared = Members::new();
        schema_members(document, schema, &mut shared);
        let mut schemas = Vec::new();
        for alternative in alternatives {
            let mut members = shared.clone();
            schema_members(document, alternative, &mut members);
            schemas.push(members);
        }
        if schemas.iter().all(BTreeMap::is_empty) {
            continue;
        }
        let ts: Vec<_> = ts_alternatives(declaration)
            .iter()
            .map(|alternative| ts_members(&typescript, alternative))
            .collect();
        if ts.len() != schemas.len() {
            errors.push(format!(
                "{name}: the schema and TypeScript have other alternatives"
            ));
            continue;
        }
        for (index, schema) in schemas.iter().enumerate() {
            let tags: Vec<_> = schema
                .iter()
                .filter_map(|(key, member)| Some((key, member.tag.as_ref()?)))
                .collect();
            let tagged = |ts: &&Members| {
                let tag = |key: &String| ts.get(key).and_then(|member| member.tag.as_ref());
                tags.iter().all(|(key, word)| tag(key) == Some(word))
            };
            let matched: Vec<_> = ts.iter().filter(tagged).collect();
            let ts = match (tags.is_empty(), &matched[..]) {
                (true, _) => &ts[index],
                (false, [ts]) => ts,
                (false, _) => {
                    errors.push(format!("{name}: no one TypeScript alternative is {tags:?}"));
                    continue;
                }
            };
            for (key, member) in schema {
                let error = match ts.get(key).map(|ts| ts.required) {
                    None => "is not in TypeScript",
                    Some(false) if member.required => {
                        "is always there, so TypeScript must require it"
                    }
                    Some(true) if !member.required => {
                        "may be left out, so TypeScript must make it optional"
                    }
                    Some(_) => continue,
                };
                errors.push(format!("{name}.{key} {error}"));
            }
        }
    }
    errors
}

#[test]
fn typescript_requires_exactly_what_the_schema_does() {
    let errors = presence_errors(&super::document(false), &crate::typescript::generate());
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

/// The TypeScript type of the member `key` of the object type `name`.
fn ts_member_type<'a>(typescript: &'a str, name: &str, key: &str) -> &'a str {
    let declaration = declared(typescript, name).unwrap_or_else(|| panic!("no {name}"));
    let object = declaration
        .trim()
        .strip_prefix('{')
        .and_then(|d| d.strip_suffix('}'));
    let object = object.unwrap_or_else(|| panic!("{name} is not one object"));
    split_outside(object, ',')
        .into_iter()
        .find_map(|member| {
            let (member, value) = member.split_once(':')?;
            (member.trim().trim_end_matches('?') == key).then(|| value.trim())
        })
        .unwrap_or_else(|| panic!("{name} has no {key}"))
}

/// Only a server writes a rule with what it comes to, so TypeScript reads
/// its list kind and sort keys open through the same generated types that
/// params take closed: `SyncRule` has exactly the members `fromServer`'s
/// schema gives it, and each word the schema marks open is open there.
#[test]
fn sync_rule_reads_open_the_words_its_spec_takes_closed() {
    let document = super::document(false);
    let typescript = crate::typescript::generate();
    let typescript = format!("{}\n", uncommented(&format!("\n{typescript}")));
    let defs = |side| document["$defs"][side]["$defs"].as_object().unwrap();
    let (written, read) = (defs("fromServer"), defs("toServer"));
    assert!(written.contains_key("SyncRule") && !read.contains_key("SyncRule"));

    let mut schema = Members::new();
    schema_members(&document, &written["SyncRule"], &mut schema);
    let ts = ts_members(&typescript, declared(&typescript, "SyncRule").unwrap());
    let presence = |members: &Members| {
        let presence = members
            .iter()
            .map(|(key, member)| (key.clone(), member.required));
        presence.collect::<Vec<_>>()
    };
    assert_eq!(presence(&ts), presence(&schema));

    // The schema's way from a rule to each word, and TypeScript's.
    let refers = |schema: &Value, to: &str| {
        let reference = schema["$ref"].as_str().or(schema["items"]["$ref"].as_str());
        assert_eq!(reference, Some(&*format!("#/$defs/fromServer/$defs/{to}")));
    };
    let member = |name: &str, key: &str| &written[name]["properties"][key];
    refers(member("SyncRule", "list"), "ListKind");
    refers(member("SyncRule", "query"), "Query");
    refers(member("Query", "sort"), "Sort");
    refers(member("Sort", "key"), "SortKey");
    for word in ["ListKind", "SortKey"] {
        assert_eq!(written[word]["x-ritornel-enum-class"], "open", "{word}");
        assert!(read.contains_key(word), "params take {word}");
    }
    assert_eq!(declared(&typescript, "Open"), Some("T | (string & {})"));
    let member = |name, key| ts_member_type(&typescript, name, key);
    assert_eq!(member("SyncRule", "list"), "Open<ListKind>");
    assert_eq!(member("SyncRule", "query"), "Query<Open<SortKey>>");
    assert_eq!(member("Query", "sort"), "Array<Sort<K>>");
    assert_eq!(member("Sort", "key"), "K");
    for closed in [
        "Sort<K = SortKey>",
        "Query<K = SortKey>",
        "SyncRuleSpec<L = ListKind, K = SortKey>",
    ] {
        assert!(
            typescript.contains(&format!("\nexport type {closed} = ")),
            "{closed}"
        );
    }
    let rules = member("SetDeviceParams", "rules");
    assert_eq!(rules, "Array<SyncRuleSpec<ListKind, SortKey>>");
}

/// Where the names of `text` that are `name` end, each with what is before it.
fn uses<'a>(text: &'a str, name: &str) -> Vec<(&'a str, &'a str)> {
    let part = |of: char| of.is_ascii_alphanumeric() || of == '_';
    let found = text.match_indices(name).map(|(at, _)| {
        let (before, rest) = text.split_at(at);
        (before, &rest[name.len()..])
    });
    found
        .filter(|(before, after)| !before.ends_with(part) && !after.starts_with(part))
        .collect()
}

/// Each type a server writes that TypeScript gives a closed word list where
/// the schema has it open. Such a list is one that params take too, and an
/// answer has it as `Open<Word>`. A generic type takes the closed list unless
/// it is told otherwise, so an answer has to tell it.
fn closed_word_errors(document: &Value, typescript: &str) -> Vec<String> {
    let typescript = format!("{}\n", uncommented(&format!("\n{typescript}")));
    let written = document["$defs"]["fromServer"]["$defs"]
        .as_object()
        .unwrap();
    let open = |schema: &Value| schema["x-ritornel-enum-class"] == "open";
    let closed_here = written.iter().filter(|(name, schema)| {
        let ts = declared(&typescript, name).unwrap_or_default();
        open(schema) && !ts.contains("(string & {})")
    });
    let words: Vec<&str> = closed_here.map(|(name, _)| name.as_str()).collect();
    assert!(!words.is_empty(), "no word list is open in answers alone");
    let generics = typescript.lines().filter_map(|line| {
        let head = line.strip_prefix("export type ")?.split(" = {").next()?;
        let (name, given) = head.split_once('<')?;
        let takes = words.iter().any(|word| !uses(given, word).is_empty());
        takes.then_some(name)
    });
    let generics: Vec<&str> = generics.collect();
    let mut errors = Vec::new();
    for name in written
        .keys()
        .filter(|name| !words.contains(&name.as_str()))
    {
        let generic = name.split("_of_").next().unwrap();
        let Some(ts) = declared(&typescript, generic) else {
            continue;
        };
        for word in &words {
            if uses(ts, word)
                .iter()
                .any(|(before, _)| !before.ends_with("Open<"))
            {
                errors.push(format!("{name} has {word} closed"));
            }
        }
        for generic in &generics {
            if uses(ts, generic)
                .iter()
                .any(|(_, after)| !after.starts_with('<'))
            {
                errors.push(format!("{name} has {generic} with its words closed"));
            }
        }
    }
    errors
}

#[test]
fn typescript_leaves_every_open_word_in_an_answer_open() {
    let mut errors = closed_word_errors(&super::document(false), &crate::typescript::generate());
    // An answer has a predicate only within a device's rule, and none holds a
    // `match`: see `Predicate::list_only`.
    let in_no_rule = errors
        .iter()
        .position(|of| of == "Predicate has MatchState closed");
    errors.remove(in_no_rule.expect("the exception is needed still"));
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn open_word_audit_catches_a_closed_word_and_a_generic_left_to_its_default() {
    use serde_json::json;
    let word = json!({ "enum": ["a"], "x-ritornel-enum-class": "open" });
    let any = json!({});
    let document = json!({ "$defs": { "fromServer": { "$defs": {
        "Mode": word, "Kind": word, "Good": any, "Bad": any, "Lists": any, "Told": any,
        "Left": any, "Given": any, "Sort": any,
    } } } });
    let typescript = r#"export type Mode = "a" | (string & {});
export type Kind = "a";
export type Open<T> = T | (string & {});
export type Sort<K = Kind> = { by: K, };
export type Good = { mode: Mode, kind?: Open<Kind>, kinds: Array<Open<Kind>>, KindOf: string, };
export type Bad = { open: Open<Kind>, kind: Kind, };
export type Lists = { kinds: Array<Kind>, };
export type Told = { sort: Sort<Open<Kind>>, };
export type Left = { sort: Sort, };
export type Given = { sort: Sort<Kind>, };
"#;
    assert_eq!(
        closed_word_errors(&document, typescript),
        [
            "Bad has Kind closed",
            "Given has Kind closed",
            "Left has Sort with its words closed",
            "Lists has Kind closed",
        ]
    );
}

#[test]
fn presence_audit_reads_each_alternative_and_intersection() {
    use serde_json::json;
    let object = |properties, required| json!({ "properties": properties, "required": required });
    let any = json!({});
    let kind = |tag| json!({ "const": tag });
    let document = json!({ "$defs": {
        "fromServer": { "$defs": {
            "Shared": object(json!({ "loved": any }), json!(["loved"])),
        } },
        "toServer": { "$defs": {
            "Shared": object(json!({ "loved": any }), json!([])),
            "Params": object(
                json!({ "offset": any, "limit": any, "commandId": any }),
                json!(["commandId"]),
            ),
            "Edit": { "oneOf": [
                object(json!({ "type": kind("b"), "at": any }), json!(["type", "at"])),
                object(json!({ "type": kind("a"), "at": any }), json!(["type"])),
                object(
                    json!({ "type": kind("c"), "stop": any, "why": any }),
                    json!(["type", "why"]),
                ),
            ] },
        } },
    } });
    let typescript = r#"export type Shared = { loved?: boolean, };
export type Params = {
  /** offset: the first. */
  offset?: number,
  limit: number,
  "commandId"?: string,
};
export type Edit = { "type": "a", at: number, }
  | { "type": "b", at?: number, } | { "type": "c" } & Stop;
export type Stop = { stop: boolean, };
"#;
    assert_eq!(
        presence_errors(&document, typescript),
        [
            "Shared.loved is always there, so TypeScript must require it",
            "Edit.at is always there, so TypeScript must require it",
            "Edit.at may be left out, so TypeScript must make it optional",
            "Edit.stop may be left out, so TypeScript must make it optional",
            "Edit.why is not in TypeScript",
            "Params.commandId is always there, so TypeScript must require it",
            "Params.limit may be left out, so TypeScript must make it optional",
        ]
    );
}

#[test]
fn presence_audit_catches_a_dropped_intersection_swapped_tags_and_a_loosened_generic() {
    let document = super::document(false);
    let typescript = crate::typescript::generate();
    let caught = |typescript: &str, error: &str| {
        let errors = presence_errors(&document, typescript);
        assert!(
            errors.iter().any(|e| e == error),
            "{error} not in {errors:?}"
        );
    };
    let changed = |from: &str, to: &str| {
        assert_eq!(typescript.matches(from).count(), 1, "{from}");
        typescript.replacen(from, to, 1)
    };
    let servers = "{ \"topic\": \"servers\" }";
    let dropped = changed(&format!("{servers} & ServersEvent"), servers);
    caught(&dropped, "Event.server is not in TypeScript");
    // The first two tags of `TranscodeItem`, each where the other was.
    let start = typescript.find("export type TranscodeItem = ").unwrap();
    let end = start + 1 + typescript[start + 1..].find("\nexport type ").unwrap();
    let item = &typescript[start..end];
    let (encoded, passed) = ("\"type\": \"encoded\"", "\"type\": \"passed_through\"");
    let swapped = item
        .replace(encoded, "!")
        .replace(passed, encoded)
        .replace('!', passed);
    let swapped = typescript.replace(item, &swapped);
    caught(&swapped, "TranscodeItem.key is not in TypeScript");
    let loosened = changed("  items: Array<T>,", "  items?: Array<T>,");
    caught(
        &loosened,
        "Page_of_TrackRow.items is always there, so TypeScript must require it",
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

/// Skips what follows a meta's path, up to the next comma, as tokens: a
/// value need not be an expression, as `ts(concrete(K = Open<SortKey>))`'s
/// is a type.
fn skip_meta_value(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<()> {
    meta.input.step(|cursor| {
        let mut rest = *cursor;
        while rest.punct().is_none_or(|(punct, _)| punct.as_char() != ',') {
            let Some((_, next)) = rest.token_tree() else {
                break;
            };
            rest = next;
        }
        Ok(((), rest))
    })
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
                // A word for whether there is a token, and none of it.
                let is_state = owner == "LookupService" && name == "token";
                if is_secret_name && !is_state {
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
        ("LookupService", "token"),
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
