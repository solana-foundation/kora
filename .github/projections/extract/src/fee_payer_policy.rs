use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use serde_json::{Value, json};
use syn::{
    Expr, Fields, File, Lit, Member, Type, Visibility,
    visit::{self, Visit},
};

use crate::{
    Extraction, Request, absent, evidence, fail,
    source::{self, is_ident, is_punct},
};

const SRC: &str = "crates/lib/src/";
const CONFIG: &str = "crates/lib/src/config.rs";
const MACROS: &str = "crates/lib/src/validator/macros.rs";
const PROPS_DIR: &str = "crates/lib/src/validator/transaction_validator/fee_payer_policy_props/";
const SIGNER_FIELDS: [&str; 3] = ["is_2022", "multisig_signers", "extra_signers"];
const INSTRUCTION_PREFIXES: [&str; 3] = ["SplToken", "System", "Alt"];

struct Rule {
    id: String,
    program: String,
    label: String,
    gate: Option<String>,
    roles: Vec<String>,
    when: String,
    message: String,
    path: String,
    line: usize,
}

struct Rejection {
    function: String,
    message: String,
    line: usize,
}

struct Flag {
    kind: String,
    default: String,
    serde_default: bool,
    group: String,
}

struct PolicyStruct {
    derive_default: bool,
    serde_default: bool,
    fields: Vec<(String, String, Vec<syn::Attribute>)>,
}

pub fn extract(request: &Request) -> Value {
    if !request.has(CONFIG) {
        return absent(CONFIG);
    }
    let config = source::parse(CONFIG, &request.read(CONFIG));
    let (groups, flags) = parse_flags(&config);

    let mut rules = Vec::new();
    let mut reads = BTreeSet::new();
    let mut rejections: BTreeMap<String, Vec<Rejection>> = BTreeMap::new();
    for path in source_files(request) {
        let file = source::parse(path, &request.read(path));
        let functions = source::Functions::of(&file);
        let levels = source::levels(file.to_token_stream());
        for level in &levels {
            for index in 0..level.len() {
                for flag in flag_reads(level, index) {
                    reads.insert((
                        flag,
                        format!("{path}::{}", functions.at(source::offset(&level[index]))),
                    ));
                }
                if path == MACROS {
                    continue;
                }
                if let Some(args) = source::macro_call(level, index, "deny_fee_payer") {
                    rules.extend(parse_rule(path, &level[index], args));
                }
                if let Some(message) = rejection(level, index) {
                    rejections.entry(path.clone()).or_default().push(Rejection {
                        function: functions.at(source::offset(&level[index])).to_string(),
                        message: source::squash(&message),
                        line: source::line(level[index].span()),
                    });
                }
            }
        }
    }
    rules.sort_by_key(|rule| (rule.path.clone(), rule.line));
    for found in rejections.values_mut() {
        found.sort_by_key(|item| item.line);
    }

    let mut out = Extraction::default();
    for (group, kind) in &groups {
        let id = format!("policy:{group}");
        let label = group.rsplit('.').next().unwrap_or(group);
        out.entity(
            &id,
            "type",
            label,
            json!({"signature": format!("struct {kind}")}),
            Some(evidence(CONFIG, None)),
        );
        if let Some((parent, _)) = group.rsplit_once('.') {
            out.relate("contains", &format!("policy:{parent}"), &id);
        }
    }

    let mut readers: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (flag, place) in &reads {
        readers.entry(flag).or_default().insert(place);
    }
    for (path, flag) in &flags {
        let id = format!("flag:{path}");
        let label = path.rsplit('.').next().unwrap_or(path);
        let read_in: Vec<&str> =
            readers.get(path.as_str()).map(|set| set.iter().copied().collect()).unwrap_or_default();
        let data = json!({
            "signature": format!("{} = {}", flag.kind, flag.default),
            "default": flag.default,
            "serdeDefault": flag.serde_default,
            "readIn": read_in,
        });
        out.entity(&id, "property", label, data, Some(evidence(CONFIG, None)));
        if !flag.group.is_empty() {
            out.relate("contains", &format!("policy:{}", flag.group), &id);
        }
    }

    for rule in &rules {
        let program_id = format!("program:{}", rule.program);
        if !out.has(&program_id) {
            let mut data = json!({"signature": format!("program {}", rule.program)});
            let props = format!("{PROPS_DIR}{}.rs", rule.program.replace('-', "_"));
            if request.has(&props) {
                data["propsFile"] = json!(props);
            }
            out.entity(&program_id, "type", &rule.program, data, None);
        }
        let signature = match &rule.gate {
            Some(gate) => format!("deny when {} unless {gate}", rule.when),
            None => format!("deny when {} (always)", rule.when),
        };
        let data = json!({
            "signature": signature,
            "gate": rule.gate.as_deref().unwrap_or("always"),
            "roles": rule.roles,
            "when": rule.when,
            "message": rule.message,
        });
        out.entity(
            &rule.id,
            "member",
            &rule.label,
            data,
            Some(evidence(&rule.path, Some(rule.line))),
        );
        out.relate("contains", &program_id, &rule.id);
        if let Some(gate) = &rule.gate
            && out.has(&format!("flag:{gate}"))
        {
            out.relate("gated-by", &rule.id, &format!("flag:{gate}"));
        }
    }

    for (path, found) in &rejections {
        let file_id = format!("file:{path}");
        let short = &path[SRC.len()..];
        let data = json!({"signature": "hand-written fee payer rejections"});
        out.entity(&file_id, "type", short, data, Some(evidence(path, None)));
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for item in found {
            let base = format!("reject:{short}:{}:{}", item.function, slug(&item.message));
            let count = seen.entry(base.clone()).or_default();
            *count += 1;
            let id = if *count == 1 { base } else { format!("{base}#{count}") };
            let data = json!({"signature": item.message, "function": item.function});
            out.entity(
                &id,
                "function",
                &item.function,
                data,
                Some(evidence(path, Some(item.line))),
            );
            out.relate("contains", &file_id, &id);
        }
    }
    out.finish()
}

fn source_files(request: &Request) -> Vec<&String> {
    request
        .files()
        .iter()
        .filter(|path| {
            path.starts_with(SRC)
                && path.ends_with(".rs")
                && !path.contains("fee_payer_policy_props/")
                && !path.ends_with("/tests.rs")
                && !path.ends_with("_props.rs")
                && !path.contains("/tests/")
                && !path.contains("test_utils")
        })
        .collect()
}

fn program_of(path: &str) -> String {
    let stem = path.rsplit('/').next().unwrap_or(path);
    stem.strip_suffix(".rs").unwrap_or(stem).replace('_', "-")
}

fn readable(expr: &str) -> String {
    let expr =
        source::squash(expr).replace("self.fee_payer_pubkey", "fee_payer").replace("self.", "");
    let chars: Vec<char> = expr.chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::new();
    for (index, &c) in chars.iter().enumerate() {
        let deref = c == '*'
            && chars.get(index + 1).is_some_and(|&next| word(next))
            && !(index > 0 && (word(chars[index - 1]) || chars[index - 1] == ')'));
        if !deref {
            out.push(c);
        }
    }
    match out.strip_prefix('(').and_then(|inner| inner.strip_suffix(')')) {
        Some(inner) => inner.to_string(),
        None => out,
    }
}

fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(80).collect()
}

fn parse_rule(path: &str, at: &TokenTree, args: TokenStream) -> Vec<Rule> {
    let line = source::line(at.span());
    let here = format!("{path}:{line}");
    let args = source::split_commas(args);
    let arrow = args.get(2).and_then(|arg| {
        (0..arg.len().saturating_sub(1))
            .find(|&index| is_punct(&arg[index], '=') && is_punct(&arg[index + 1], '>'))
    });
    let (Some(arrow), 4 | 5) = (arrow, args.len()) else {
        fail(&format!("{here}: unrecognised deny_fee_payer! call"));
    };
    let variant = args[1]
        .iter()
        .rev()
        .find_map(source::ident)
        .unwrap_or_else(|| fail(&format!("{here}: no instruction variant")));
    let pattern = &args[2][..arrow];
    let used = &args[2][arrow + 2..];

    let fields: Vec<String> = pattern
        .iter()
        .find_map(|tree| match tree {
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
                Some(group.stream())
            }
            _ => None,
        })
        .map(|stream| {
            source::split_commas(stream)
                .into_iter()
                .map(|part| {
                    let end =
                        part.iter().position(|tree| is_punct(tree, ':')).unwrap_or(part.len());
                    source::tokens_text(part[..end].iter().cloned())
                })
                .filter(|name| !name.is_empty() && name != "..")
                .collect()
        })
        .unwrap_or_default();
    let mut roles: Vec<String> =
        fields.into_iter().filter(|field| !SIGNER_FIELDS.contains(&field.as_str())).collect();
    roles.sort();

    let message = source::string_literal(&args[args.len() - 1])
        .unwrap_or_else(|| fail(&format!("{here}: message is not a string literal")));

    let mut programs = vec![program_of(path)];
    let mut gates = vec![None];
    if args.len() == 5 {
        let clause = &args[3];
        if !clause.first().is_some_and(|tree| is_ident(tree, "unless")) {
            fail(&format!("{here}: expected an unless clause"));
        }
        let rest = &clause[1..];
        if let [first, TokenTree::Group(group), dot, TokenTree::Ident(flag)] = rest
            && is_ident(first, "token_policy")
            && group.delimiter() == Delimiter::Parenthesis
            && is_punct(dot, '.')
        {
            programs = vec!["spl-token".to_string(), "token-2022".to_string()];
            gates = vec![Some(format!("spl_token.{flag}")), Some(format!("token_2022.{flag}"))];
        } else {
            let unless = source::tokens_text(rest.iter().cloned());
            let gate = match unless.strip_prefix("self.fee_payer_policy.") {
                Some(path)
                    if !path.is_empty()
                        && path.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') =>
                {
                    path.to_string()
                }
                _ => readable(&unless),
            };
            gates = vec![Some(gate)];
        }
    }

    let mut label = variant.clone();
    for prefix in INSTRUCTION_PREFIXES {
        if label.starts_with(prefix) && label != prefix {
            label = label[prefix.len()..].to_string();
            break;
        }
    }
    let when = readable(&source::tokens_text(used.iter().cloned()));
    let token_family = programs.len() == 2;
    programs
        .into_iter()
        .zip(gates)
        .map(|(program, gate)| {
            let message = match &gate {
                Some(gate) if token_family => {
                    let family = if gate.starts_with("spl_token.") {
                        "SPL Token"
                    } else {
                        "Token2022 Token"
                    };
                    format!("Fee payer cannot be used for '{family} {message}'")
                }
                _ => message.clone(),
            };
            let suffix = match &gate {
                Some(gate) => gate.clone(),
                None => format!("always:{}", roles.join("+")),
            };
            Rule {
                id: format!("rule:{program}:{label}:{suffix}"),
                program,
                label: label.clone(),
                gate,
                roles: roles.clone(),
                when: when.clone(),
                message,
                path: path.to_string(),
                line,
            }
        })
        .collect()
}

fn rejection(level: &[TokenTree], index: usize) -> Option<String> {
    let window = level.get(index..index + 5)?;
    let matches = is_ident(&window[0], "KoraError")
        && is_punct(&window[1], ':')
        && is_punct(&window[2], ':')
        && is_ident(&window[3], "InvalidTransaction");
    if !matches {
        return None;
    }
    let message = source::first_string(source::paren_group(Some(&window[4]))?)?;
    message.to_lowercase().contains("fee payer").then_some(message)
}

fn flag_reads(level: &[TokenTree], index: usize) -> Vec<String> {
    if is_ident(&level[index], "token_policy")
        && source::paren_group(level.get(index + 1)).is_some()
        && level.get(index + 2).is_some_and(|tree| is_punct(tree, '.'))
        && let Some(flag) = level.get(index + 3).and_then(source::ident)
    {
        return vec![format!("spl_token.{flag}"), format!("token_2022.{flag}")];
    }
    if !is_ident(&level[index], "fee_payer_policy") {
        return Vec::new();
    }
    let mut chain = Vec::new();
    let mut next = index + 1;
    while level.get(next).is_some_and(|tree| is_punct(tree, '.'))
        && let Some(name) = level.get(next + 1).and_then(source::ident)
    {
        chain.push(name);
        next += 2;
    }
    if source::paren_group(level.get(next)).is_some() {
        chain.pop();
    }
    let lowercase = |name: &String| {
        name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    let chain: Vec<String> = chain.into_iter().take_while(lowercase).collect();
    if chain.len() < 2 { Vec::new() } else { vec![chain.join(".")] }
}

fn parse_flags(config: &File) -> (BTreeMap<String, String>, BTreeMap<String, Flag>) {
    let mut collector = ConfigStructs::default();
    collector.visit_file(config);
    if !collector.structs.contains_key("FeePayerPolicy") {
        fail(&format!("{CONFIG}: FeePayerPolicy not found"));
    }
    let mut groups = BTreeMap::new();
    let mut flags = BTreeMap::new();
    walk(&collector, "FeePayerPolicy", "", 0, &mut groups, &mut flags);
    (groups, flags)
}

fn walk(
    config: &ConfigStructs,
    name: &str,
    prefix: &str,
    depth: usize,
    groups: &mut BTreeMap<String, String>,
    flags: &mut BTreeMap<String, Flag>,
) {
    if depth > 8 {
        fail(&format!("{CONFIG}: FeePayerPolicy nesting too deep at {prefix}"));
    }
    let info = &config.structs[name];
    let manual = config.defaults.get(name);
    for (field, kind, attrs) in &info.fields {
        let path = if prefix.is_empty() { field.clone() } else { format!("{prefix}.{field}") };
        if config.structs.contains_key(kind) {
            groups.insert(path.clone(), kind.clone());
            walk(config, kind, &path, depth + 1, groups, flags);
            continue;
        }
        let serde = source::serde_args(attrs);
        let default = if let Some(function) = source::serde_value(&serde, "default") {
            format!("custom: {function}")
        } else if let Some(manual) = manual {
            manual.get(field).cloned().unwrap_or_else(|| "unknown".to_string())
        } else if info.derive_default && kind == "bool" {
            "false".to_string()
        } else {
            "unknown".to_string()
        };
        let flag = Flag {
            kind: kind.clone(),
            default,
            serde_default: info.serde_default || source::serde_has(&serde, "default"),
            group: prefix.to_string(),
        };
        flags.insert(path, flag);
    }
}

#[derive(Default)]
struct ConfigStructs {
    structs: BTreeMap<String, PolicyStruct>,
    defaults: BTreeMap<String, BTreeMap<String, String>>,
}

impl<'a> Visit<'a> for ConfigStructs {
    fn visit_item_struct(&mut self, item: &'a syn::ItemStruct) {
        if let (Visibility::Public(_), Fields::Named(named)) = (&item.vis, &item.fields) {
            let fields = named
                .named
                .iter()
                .filter(|field| matches!(field.vis, Visibility::Public(_)))
                .filter_map(|field| {
                    let name = field.ident.as_ref()?.to_string();
                    Some((name, source::text(&field.ty), field.attrs.clone()))
                })
                .collect();
            let serde = source::serde_args(&item.attrs);
            self.structs.entry(item.ident.to_string()).or_insert(PolicyStruct {
                derive_default: source::derives(&item.attrs, "Default"),
                serde_default: source::serde_has(&serde, "default"),
                fields,
            });
        }
        visit::visit_item_struct(self, item);
    }

    fn visit_item_impl(&mut self, item: &'a syn::ItemImpl) {
        let is_default = item.trait_.as_ref().is_some_and(|(_, path, _)| {
            path.segments.last().is_some_and(|segment| segment.ident == "Default")
        });
        if is_default
            && let Type::Path(self_type) = &*item.self_ty
            && let Some(segment) = self_type.path.segments.last()
        {
            let mut bools = BoolFields::default();
            bools.visit_item_impl(item);
            self.defaults.entry(segment.ident.to_string()).or_insert(bools.0);
        }
        visit::visit_item_impl(self, item);
    }
}

#[derive(Default)]
struct BoolFields(BTreeMap<String, String>);

impl<'a> Visit<'a> for BoolFields {
    fn visit_field_value(&mut self, field: &'a syn::FieldValue) {
        if let (Member::Named(name), Expr::Lit(literal)) = (&field.member, &field.expr)
            && let Lit::Bool(value) = &literal.lit
        {
            self.0.insert(name.to_string(), value.value.to_string());
        }
        visit::visit_field_value(self, field);
    }
}
