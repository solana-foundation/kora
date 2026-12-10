use std::ops::Range;

use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use quote::ToTokens;
use syn::{
    Attribute, Block, File, ImplItem, Item, Meta,
    visit::{self, Visit},
    visit_mut::{self, VisitMut},
};

use crate::fail;

pub fn parse(path: &str, text: &str) -> File {
    let mut file = syn::parse_file(text).unwrap_or_else(|error| {
        let at = error.span().start();
        fail(&format!("{path}:{}:{}: {error}", at.line, at.column + 1))
    });
    StripTests.visit_file_mut(&mut file);
    file
}

struct StripTests;

impl VisitMut for StripTests {
    fn visit_file_mut(&mut self, file: &mut File) {
        file.items.retain(|item| !is_cfg_test(item_attrs(item)));
        visit_mut::visit_file_mut(self, file);
    }

    fn visit_item_mod_mut(&mut self, module: &mut syn::ItemMod) {
        if let Some((_, items)) = &mut module.content {
            items.retain(|item| !is_cfg_test(item_attrs(item)));
        }
        visit_mut::visit_item_mod_mut(self, module);
    }

    fn visit_item_impl_mut(&mut self, block: &mut syn::ItemImpl) {
        block.items.retain(|item| !is_cfg_test(impl_item_attrs(item)));
        visit_mut::visit_item_impl_mut(self, block);
    }
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(item) => &item.attrs,
        Item::Enum(item) => &item.attrs,
        Item::ExternCrate(item) => &item.attrs,
        Item::Fn(item) => &item.attrs,
        Item::ForeignMod(item) => &item.attrs,
        Item::Impl(item) => &item.attrs,
        Item::Macro(item) => &item.attrs,
        Item::Mod(item) => &item.attrs,
        Item::Static(item) => &item.attrs,
        Item::Struct(item) => &item.attrs,
        Item::Trait(item) => &item.attrs,
        Item::TraitAlias(item) => &item.attrs,
        Item::Type(item) => &item.attrs,
        Item::Union(item) => &item.attrs,
        Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

fn impl_item_attrs(item: &ImplItem) -> &[Attribute] {
    match item {
        ImplItem::Const(item) => &item.attrs,
        ImplItem::Fn(item) => &item.attrs,
        ImplItem::Type(item) => &item.attrs,
        ImplItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && matches!(&attr.meta, Meta::List(list) if list.tokens.to_string() == "test")
    })
}

pub fn text(node: &impl ToTokens) -> String {
    tokens_text(node.to_token_stream())
}

pub fn tokens_text(tokens: impl IntoIterator<Item = TokenTree>) -> String {
    let mut pieces = Vec::new();
    for tree in tokens {
        push_pieces(tree, &mut pieces);
    }
    let mut out = String::new();
    let mut last_end = None;
    for (range, piece) in pieces {
        if last_end.is_some_and(|end| end != range.start) {
            out.push(' ');
        }
        out.push_str(&piece);
        last_end = Some(range.end);
    }
    out
}

fn push_pieces(tree: TokenTree, pieces: &mut Vec<(Range<usize>, String)>) {
    let TokenTree::Group(group) = tree else {
        pieces.push((tree.span().byte_range(), tree.to_string()));
        return;
    };
    let delimiters = match group.delimiter() {
        Delimiter::Parenthesis => Some(("(", ")")),
        Delimiter::Brace => Some(("{", "}")),
        Delimiter::Bracket => Some(("[", "]")),
        Delimiter::None => None,
    };
    if let Some((open, _)) = delimiters {
        pieces.push((group.span_open().byte_range(), open.to_string()));
    }
    for tree in group.stream() {
        push_pieces(tree, pieces);
    }
    if let Some((_, close)) = delimiters {
        pieces.push((group.span_close().byte_range(), close.to_string()));
    }
}

pub fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn line(span: Span) -> usize {
    span.start().line
}

pub fn offset(tree: &TokenTree) -> usize {
    tree.span().byte_range().start
}

pub fn ident(tree: &TokenTree) -> Option<String> {
    match tree {
        TokenTree::Ident(ident) => Some(ident.to_string()),
        _ => None,
    }
}

pub fn is_ident(tree: &TokenTree, name: &str) -> bool {
    matches!(tree, TokenTree::Ident(ident) if ident == name)
}

pub fn is_punct(tree: &TokenTree, ch: char) -> bool {
    matches!(tree, TokenTree::Punct(punct) if punct.as_char() == ch)
}

pub fn paren_group(tree: Option<&TokenTree>) -> Option<TokenStream> {
    match tree {
        Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis => {
            Some(group.stream())
        }
        _ => None,
    }
}

pub fn levels(tokens: TokenStream) -> Vec<Vec<TokenTree>> {
    let mut out = Vec::new();
    collect_levels(tokens, &mut out);
    out
}

fn collect_levels(tokens: TokenStream, out: &mut Vec<Vec<TokenTree>>) {
    let level: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, tree) in level.iter().enumerate() {
        let macro_rules_body = index >= 3
            && is_ident(&level[index - 3], "macro_rules")
            && is_punct(&level[index - 2], '!');
        if let TokenTree::Group(group) = tree
            && !macro_rules_body
        {
            collect_levels(group.stream(), out);
        }
    }
    out.push(level);
}

pub fn macro_call(level: &[TokenTree], index: usize, name: &str) -> Option<TokenStream> {
    if !is_ident(&level[index], name)
        || !level.get(index + 1).is_some_and(|tree| is_punct(tree, '!'))
    {
        return None;
    }
    paren_group(level.get(index + 2))
}

pub fn split_commas(tokens: TokenStream) -> Vec<Vec<TokenTree>> {
    let mut parts = vec![Vec::new()];
    for tree in tokens {
        if is_punct(&tree, ',') {
            parts.push(Vec::new());
        } else if let Some(part) = parts.last_mut() {
            part.push(tree);
        }
    }
    if parts.last().is_some_and(Vec::is_empty) {
        parts.pop();
    }
    parts
}

fn literal_string(tree: &TokenTree) -> Option<String> {
    let TokenTree::Literal(_) = tree else { return None };
    syn::parse2::<syn::LitStr>(tree.clone().into()).ok().map(|literal| literal.value())
}

pub fn string_literal(tokens: &[TokenTree]) -> Option<String> {
    match tokens {
        [tree] => literal_string(tree),
        _ => None,
    }
}

pub fn first_string(tokens: TokenStream) -> Option<String> {
    tokens.into_iter().find_map(|tree| match &tree {
        TokenTree::Group(group) => first_string(group.stream()),
        _ => literal_string(&tree),
    })
}

pub fn derives(attrs: &[Attribute], name: &str) -> bool {
    attrs.iter().filter(|attr| attr.path().is_ident("derive")).any(|attr| {
        let mut found = false;
        let _ = attr.parse_nested_meta(|meta| {
            found |= meta.path.segments.last().is_some_and(|segment| segment.ident == name);
            Ok(())
        });
        found
    })
}

pub fn serde_args(attrs: &[Attribute]) -> Vec<(String, Option<String>)> {
    let mut args = Vec::new();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        let parsed = attr.parse_nested_meta(|meta| {
            let key = text(&meta.path);
            let value = if meta.input.peek(syn::Token![=]) {
                let value: syn::Expr = meta.value()?.parse()?;
                Some(match &value {
                    syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(literal), .. }) => {
                        literal.value()
                    }
                    other => text(other),
                })
            } else if meta.input.peek(syn::token::Paren) {
                let content;
                syn::parenthesized!(content in meta.input);
                Some(tokens_text(content.parse::<TokenStream>()?))
            } else {
                None
            };
            args.push((key, value));
            Ok(())
        });
        if let Err(error) = parsed {
            fail(&format!("line {}: unreadable serde attribute: {error}", line(error.span())));
        }
    }
    args
}

pub fn serde_value<'a>(args: &'a [(String, Option<String>)], key: &str) -> Option<&'a str> {
    args.iter().find_map(|(name, value)| (name == key).then_some(value.as_deref()).flatten())
}

pub fn serde_has(args: &[(String, Option<String>)], key: &str) -> bool {
    args.iter().any(|(name, _)| name == key)
}

pub struct Functions(Vec<(usize, usize, String)>);

impl Functions {
    pub fn of(file: &File) -> Self {
        let mut functions = Self(Vec::new());
        functions.visit_file(file);
        functions
    }

    pub fn at(&self, offset: usize) -> &str {
        self.0
            .iter()
            .filter(|(start, end, _)| *start <= offset && offset < *end)
            .max_by_key(|(start, ..)| *start)
            .map_or("", |(.., name)| name)
    }

    fn add(&mut self, name: &syn::Ident, block: &Block) {
        let span = block.brace_token.span;
        self.0.push((
            span.open().byte_range().start,
            span.close().byte_range().end,
            name.to_string(),
        ));
    }
}

impl<'a> Visit<'a> for Functions {
    fn visit_item_fn(&mut self, function: &'a syn::ItemFn) {
        self.add(&function.sig.ident, &function.block);
        visit::visit_item_fn(self, function);
    }

    fn visit_impl_item_fn(&mut self, function: &'a syn::ImplItemFn) {
        self.add(&function.sig.ident, &function.block);
        visit::visit_impl_item_fn(self, function);
    }

    fn visit_trait_item_fn(&mut self, function: &'a syn::TraitItemFn) {
        if let Some(block) = &function.default {
            self.add(&function.sig.ident, block);
        }
        visit::visit_trait_item_fn(self, function);
    }
}
