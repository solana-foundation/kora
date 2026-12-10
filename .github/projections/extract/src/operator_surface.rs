use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use serde_json::{Value, json};
use syn::{
    Expr, Fields, Member, PathArguments, ReturnType, Type, Visibility,
    visit::{self, Visit},
};

use crate::{
    Extraction, Request, absent, evidence, fail,
    source::{self, is_ident, is_punct},
};

const SRC: &str = "crates/lib/src/";
const CONFIG: &str = "crates/lib/src/config.rs";
const SERVER: &str = "crates/lib/src/rpc_server/server.rs";
const SKIP_KEYS: [&str; 1] = ["validation.fee_payer_policy"];

struct ConfigStruct {
    path: String,
    line: usize,
    serde_default: bool,
    fields: Vec<Field>,
}

struct Field {
    name: String,
    kind: String,
    serde: Vec<(String, Option<String>)>,
}

struct Layer {
    name: String,
    optional: bool,
    keys: Vec<String>,
}

#[derive(Default)]
struct Index {
    path: String,
    structs: BTreeMap<String, ConfigStruct>,
    impls: BTreeMap<String, BTreeMap<String, String>>,
    consts: BTreeMap<String, String>,
    fns: BTreeMap<String, String>,
    middleware: Option<Expr>,
}

pub fn extract(request: &Request) -> Value {
    if !request.has(CONFIG) {
        return absent(CONFIG);
    }
    let mut paths: Vec<&String> = request
        .files()
        .iter()
        .filter(|path| {
            path.starts_with(SRC)
                && path.ends_with(".rs")
                && !path.contains("/tests")
                && !path.ends_with("tests.rs")
        })
        .collect();
    paths.sort_by_key(|path| (path.as_str() != CONFIG, path.as_str()));

    let mut index = Index::default();
    let mut server = None;
    for path in paths {
        let file = source::parse(path, &request.read(path));
        index.path = path.clone();
        index.visit_file(&file);
        if path == SERVER {
            server = Some(file);
        }
    }
    if !index.structs.contains_key("Config") {
        fail(&format!("{CONFIG}: struct Config not found"));
    }
    let server = server.unwrap_or_else(|| fail(&format!("{SERVER} not found")));

    let mut out = Extraction::default();
    index.walk(&mut out, "Config", "", 0);
    methods(&mut out, &server);
    middleware(&mut out, &index);
    out.finish()
}

impl Index {
    fn resolve(&self, value: &str) -> String {
        let mut value = value.strip_suffix(".to_string()").unwrap_or(value);
        value = value.strip_suffix(".into()").unwrap_or(value);
        let mut value = value.to_string();
        for _ in 0..5 {
            match self.consts.get(&value) {
                Some(next) => value = next.clone(),
                None => break,
            }
        }
        value
    }

    fn type_default(&self, kind: &str) -> String {
        let (base, optional) = inner_type(kind);
        if optional {
            return "None".to_string();
        }
        let scalar = match base {
            "bool" => Some("false"),
            "String" => Some("\"\""),
            "u8" | "u16" | "u32" | "u64" | "usize" | "i32" | "i64" => Some("0"),
            "f64" => Some("0.0"),
            _ => None,
        };
        if let Some(scalar) = scalar {
            return scalar.to_string();
        }
        if ["Vec<", "HashMap<", "HashSet<", "BTreeMap<"]
            .iter()
            .any(|prefix| base.starts_with(prefix))
        {
            return "[]".to_string();
        }
        if let Some(body) = self.impls.get(base).and_then(|values| values.get("")) {
            return body.clone();
        }
        format!("{base}::default()")
    }

    fn field_default(&self, owner: &str, field: &Field) -> (Option<String>, bool) {
        if let Some(function) = source::serde_value(&field.serde, "default") {
            let value = self.fns.get(function).cloned().unwrap_or_else(|| format!("{function}()"));
            return (Some(self.resolve(&value)), false);
        }
        if source::serde_has(&field.serde, "default") {
            return (Some(self.type_default(&field.kind)), false);
        }
        let manual = self.impls.get(owner).and_then(|values| values.get(&field.name));
        if self.structs[owner].serde_default {
            let value =
                manual.map_or_else(|| self.type_default(&field.kind), |value| self.resolve(value));
            return (Some(value), false);
        }
        if inner_type(&field.kind).1 {
            return (Some("None".to_string()), false);
        }
        match manual {
            Some(value) => (Some(self.resolve(value)), true),
            None => (None, true),
        }
    }

    fn group(&self, out: &mut Extraction, key: &str, name: &str, parent: &str) {
        let info = &self.structs[name];
        let id = format!("config:{key}");
        let label = key.rsplit('.').next().unwrap_or(key);
        let data = json!({"signature": format!("[{key}] {name}"), "name": key});
        out.entity(&id, "type", label, data, Some(evidence(&info.path, Some(info.line))));
        if !parent.is_empty() {
            out.relate("contains", &format!("config:{parent}"), &id);
        }
    }

    fn walk(&self, out: &mut Extraction, name: &str, prefix: &str, depth: usize) {
        if depth > 8 {
            fail(&format!("config nesting too deep at {prefix}"));
        }
        let info = &self.structs[name];
        for field in &info.fields {
            if source::serde_has(&field.serde, "skip")
                || source::serde_has(&field.serde, "skip_deserializing")
            {
                continue;
            }
            let key_name = source::serde_value(&field.serde, "rename").unwrap_or(&field.name);
            let key = if prefix.is_empty() {
                key_name.to_string()
            } else {
                format!("{prefix}.{key_name}")
            };
            if SKIP_KEYS.contains(&key.as_str()) {
                continue;
            }
            let (default, required) = self.field_default(name, field);
            let (base, _) = inner_type(&field.kind);
            if self.structs.contains_key(base) {
                self.group(out, &key, base, prefix);
                if required {
                    let suffix = required_text(out, prefix);
                    let data = out.data_mut(&format!("config:{key}"));
                    data["signature"] = json!(format!(
                        "{}{suffix}",
                        data["signature"].as_str().unwrap_or_default()
                    ));
                    data["required"] = json!(true);
                }
                self.walk(out, base, &key, depth + 1);
                continue;
            }
            let mut signature = field.kind.clone();
            match &default {
                Some(default) if !required => signature.push_str(&format!(" = {default}")),
                _ => signature.push_str(&required_text(out, prefix)),
            }
            let removed = field.serde.iter().any(|(_, value)| {
                value.as_deref().is_some_and(|value| value.contains("deserialize_removed_method"))
            });
            if removed {
                signature.push_str(" (removed, accepted and ignored)");
            }
            let id = format!("config:{key}");
            let mut data = json!({"signature": signature, "name": key, "type": field.kind, "required": required});
            if !required && let Some(default) = default {
                data["default"] = json!(default);
            }
            out.entity(
                &id,
                "property",
                key_name,
                data,
                Some(evidence(&info.path, Some(info.line))),
            );
            if !prefix.is_empty() {
                out.relate("contains", &format!("config:{prefix}"), &id);
            }
        }
    }
}

fn inner_type(kind: &str) -> (&str, bool) {
    match kind.strip_prefix("Option<").and_then(|rest| rest.strip_suffix('>')) {
        Some(inner) => (inner, true),
        None => (kind, false),
    }
}

fn required_text(out: &Extraction, prefix: &str) -> String {
    match out.data(&format!("config:{prefix}")) {
        Some(group) if !group["required"].as_bool().unwrap_or(false) => {
            format!(" (required when [{prefix}] is set)")
        }
        _ => " (required)".to_string(),
    }
}

fn methods(out: &mut Extraction, server: &syn::File) {
    let mut found = Vec::new();
    for level in source::levels(server.to_token_stream()) {
        for index in 0..level.len() {
            let Some(args) = source::macro_call(&level, index, "register_method_if_enabled") else {
                continue;
            };
            let args = source::split_commas(args);
            let line = source::line(level[index].span());
            let shape = match args.as_slice() {
                [module, methods, flag, name, rest @ ..]
                    if matches!(module.as_slice(), [tree] if is_ident(tree, "module"))
                        && matches!(methods.as_slice(), [tree] if is_ident(tree, "enabled_methods"))
                        && (rest.is_empty()
                            || matches!(rest, [params] if matches!(params.as_slice(), [tree] if is_ident(tree, "with_params")))) =>
                {
                    match (flag.as_slice(), source::string_literal(name)) {
                        ([TokenTree::Ident(flag)], Some(name)) => {
                            Some((flag.to_string(), name, !rest.is_empty()))
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            let Some(method) = shape else {
                fail(&format!("{SERVER}:{line}: unrecognised register_method_if_enabled! call"));
            };
            found.push(method);
        }
    }
    if found.is_empty() {
        fail("no RPC methods found");
    }
    out.entity(
        "rpc",
        "type",
        "JSON-RPC methods",
        json!({"signature": "registered by build_rpc_module"}),
        None,
    );
    for (flag, name, params) in found {
        let id = format!("rpc:{name}");
        let enabled_by = format!("kora.enabled_methods.{flag}");
        let data = json!({
            "signature": format!("{name}({}) enabled by {enabled_by}", if params { "params" } else { "" }),
            "name": name,
            "enabledBy": enabled_by,
        });
        out.entity(&id, "method", &name, data, Some(evidence(SERVER, None)));
        out.relate("contains", "rpc", &id);
        let key = format!("config:{enabled_by}");
        if out.has(&key) {
            out.relate("enabled-by", &id, &key);
        }
    }
}

fn middleware(out: &mut Extraction, index: &Index) {
    let chain = index.middleware.as_ref().unwrap_or_else(|| fail("ServiceBuilder chain not found"));
    let mut calls = Vec::new();
    if !layer_calls(chain, &mut calls) {
        fail("ServiceBuilder chain not found");
    }
    let layers: Vec<Layer> =
        calls.into_iter().map(|(optional, expr)| layer(optional, expr)).collect();
    out.entity(
        "middleware",
        "type",
        "HTTP middleware",
        json!({"signature": "outermost first"}),
        None,
    );
    for (position, layer) in layers.iter().enumerate() {
        let id = format!("layer:{}", layer.name);
        if out.has(&id) {
            fail(&format!("duplicate middleware layer {}", layer.name));
        }
        let inner = layers.get(position + 1).map_or("RPC handler", |next| next.name.as_str());
        let mut parts = vec![format!("wraps {inner}")];
        if layer.optional {
            parts.push("optional".to_string());
        }
        if !layer.keys.is_empty() {
            parts.push(format!("from {}", layer.keys.join(", ")));
        }
        let data =
            json!({"signature": parts.join("; "), "name": layer.name, "optional": layer.optional});
        out.entity(&id, "member", &layer.name, data, Some(evidence(SERVER, None)));
        out.relate("contains", "middleware", &id);
        if position + 1 < layers.len() {
            out.relate("wraps", &id, &format!("layer:{inner}"));
        }
    }
}

fn layer_calls<'a>(expr: &'a Expr, calls: &mut Vec<(bool, &'a Expr)>) -> bool {
    match expr {
        Expr::MethodCall(call) => {
            if !layer_calls(&call.receiver, calls) {
                return false;
            }
            if (call.method == "layer" || call.method == "option_layer")
                && let Some(arg) = call.args.first()
            {
                calls.push((call.method == "option_layer", arg));
            }
            true
        }
        Expr::Call(call) => match &*call.func {
            Expr::Path(path) => {
                let segments: Vec<String> =
                    path.path.segments.iter().map(|segment| segment.ident.to_string()).collect();
                segments.ends_with(&["ServiceBuilder".to_string(), "new".to_string()])
            }
            _ => false,
        },
        _ => false,
    }
}

fn idents(tokens: TokenStream, out: &mut Vec<String>) {
    for tree in tokens {
        match tree {
            TokenTree::Group(group) => idents(group.stream(), out),
            TokenTree::Ident(ident) => out.push(ident.to_string()),
            _ => {}
        }
    }
}

fn layer(optional: bool, expr: &Expr) -> Layer {
    let mut names = Vec::new();
    idents(expr.to_token_stream(), &mut names);
    let type_name = names.iter().find(|name| {
        name.len() > "Layer".len()
            && name.ends_with("Layer")
            && name.starts_with(|c: char| c.is_ascii_uppercase())
    });
    let call_name = names.iter().find(|name| {
        name.ends_with("_layer") && name.chars().all(|c| c.is_ascii_lowercase() || c == '_')
    });
    let name = match type_name.or(call_name) {
        Some(name) => name.clone(),
        None => source::text(expr).split('(').next().unwrap_or_default().to_string(),
    };

    let mut keys = BTreeSet::new();
    for level in source::levels(expr.to_token_stream()) {
        for start in 0..level.len() {
            if !is_ident(&level[start], "config") {
                continue;
            }
            let mut chain = Vec::new();
            let mut next = start + 1;
            while level.get(next).is_some_and(|tree| is_punct(tree, '.'))
                && let Some(name) = level.get(next + 1).and_then(source::ident)
            {
                chain.push(name);
                next += 2;
            }
            if chain.len() < 2 || !["kora", "validation", "metrics"].contains(&chain[0].as_str()) {
                continue;
            }
            if source::paren_group(level.get(next)).is_some() {
                let method = chain.pop().unwrap_or_default();
                if let Some(field) = method.strip_prefix("resolved_") {
                    chain.push(field.to_string());
                }
            }
            keys.insert(chain.join("."));
        }
    }
    Layer { name, optional, keys: keys.into_iter().collect() }
}

impl<'a> Visit<'a> for Index {
    fn visit_item_struct(&mut self, item: &'a syn::ItemStruct) {
        if let (Visibility::Public(visibility), Fields::Named(named)) = (&item.vis, &item.fields)
            && !self.structs.contains_key(&item.ident.to_string())
        {
            let fields = named
                .named
                .iter()
                .filter(|field| matches!(field.vis, Visibility::Public(_)))
                .filter_map(|field| {
                    Some(Field {
                        name: field.ident.as_ref()?.to_string(),
                        kind: source::text(&field.ty),
                        serde: source::serde_args(&field.attrs),
                    })
                })
                .collect();
            let serde = source::serde_args(&item.attrs);
            let info = ConfigStruct {
                path: self.path.clone(),
                line: source::line(visibility.span),
                serde_default: source::serde_has(&serde, "default"),
                fields,
            };
            self.structs.insert(item.ident.to_string(), info);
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
            && matches!(segment.arguments, PathArguments::None)
        {
            let mut finder = SelfStruct(None);
            finder.visit_item_impl(item);
            let values = match finder.0 {
                Some(fields) => fields,
                None => BTreeMap::from([(String::new(), default_body(item))]),
            };
            self.impls.entry(segment.ident.to_string()).or_insert(values);
        }
        visit::visit_item_impl(self, item);
    }

    fn visit_item_const(&mut self, item: &'a syn::ItemConst) {
        self.consts.entry(item.ident.to_string()).or_insert_with(|| source::text(&item.expr));
        visit::visit_item_const(self, item);
    }

    fn visit_impl_item_const(&mut self, item: &'a syn::ImplItemConst) {
        self.consts.entry(item.ident.to_string()).or_insert_with(|| source::text(&item.expr));
        visit::visit_impl_item_const(self, item);
    }

    fn visit_item_fn(&mut self, item: &'a syn::ItemFn) {
        self.add_fn(&item.sig, &item.block);
        visit::visit_item_fn(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'a syn::ImplItemFn) {
        self.add_fn(&item.sig, &item.block);
        visit::visit_impl_item_fn(self, item);
    }

    fn visit_local(&mut self, local: &'a syn::Local) {
        if self.path == SERVER
            && self.middleware.is_none()
            && let syn::Pat::Ident(pattern) = &local.pat
            && pattern.ident == "middleware"
            && let Some(init) = &local.init
        {
            self.middleware = Some((*init.expr).clone());
        }
        visit::visit_local(self, local);
    }
}

impl Index {
    fn add_fn(&mut self, signature: &syn::Signature, block: &syn::Block) {
        if signature.inputs.is_empty()
            && signature.generics.params.is_empty()
            && matches!(signature.output, ReturnType::Type(..))
        {
            let mut tokens = TokenStream::new();
            for statement in &block.stmts {
                statement.to_tokens(&mut tokens);
            }
            self.fns
                .entry(signature.ident.to_string())
                .or_insert_with(|| source::tokens_text(tokens));
        }
    }
}

fn default_body(item: &syn::ItemImpl) -> String {
    if let [syn::ImplItem::Fn(function)] = item.items.as_slice()
        && let [syn::Stmt::Expr(expr, None)] = function.block.stmts.as_slice()
    {
        return source::text(expr);
    }
    let mut tokens = TokenStream::new();
    for item in &item.items {
        item.to_tokens(&mut tokens);
    }
    source::tokens_text(tokens)
}

struct SelfStruct(Option<BTreeMap<String, String>>);

impl<'a> Visit<'a> for SelfStruct {
    fn visit_expr_struct(&mut self, expr: &'a syn::ExprStruct) {
        if self.0.is_none() && expr.path.is_ident("Self") {
            let fields = expr
                .fields
                .iter()
                .filter_map(|field| match &field.member {
                    Member::Named(name) => Some((name.to_string(), source::text(&field.expr))),
                    Member::Unnamed(_) => None,
                })
                .collect();
            self.0 = Some(fields);
        }
        visit::visit_expr_struct(self, expr);
    }
}
