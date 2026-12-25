use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::{Data, DeriveInput, LitStr, Type, parse_quote};

use crate::case::{RULES, RenameRule};
use crate::{doc, parse_crate_path};

/// What a variant declares with `#[child(...)]`.
#[derive(Default)]
struct Child {
    rename: Option<LitStr>,
    output: Option<Type>,
    snapshot: Option<Type>,
    error: Option<Type>,
}

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let mut krate: syn::Path = parse_quote!(::plusthree);
    let mut rename_all = None;
    let mut message: Type = parse_quote!(());
    for attr in &input.attrs {
        if attr.path().is_ident("children") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("crate") {
                    krate = parse_crate_path(&meta)?;
                } else if meta.path.is_ident("message") {
                    message = meta.value()?.parse()?;
                } else if meta.path.is_ident("rename_all") {
                    let lit: LitStr = meta.value()?.parse()?;
                    let rule = RenameRule::from_str(&lit.value()).ok_or_else(|| {
                        let names: Vec<_> = RULES.iter().map(|(n, _)| format!("\"{n}\"")).collect();
                        syn::Error::new(
                            lit.span(),
                            format!("unknown `rename_all` rule; expected one of {}", names.join(", ")),
                        )
                    })?;
                    rename_all = Some(rule);
                } else {
                    return Err(meta.error(
                        "unknown `children` attribute; expected `message = Type`, `rename_all = \"...\"` or `crate = \"path\"`",
                    ));
                }
                Ok(())
            })?;
        }
    }

    let data = match &input.data {
        Data::Enum(data) => data,
        Data::Struct(data) => {
            return Err(syn::Error::new(
                data.struct_token.span,
                "`Children` can only be derived for enums: each variant is one kind of child",
            ));
        }
        Data::Union(data) => {
            return Err(syn::Error::new(
                data.union_token.span,
                "`Children` can only be derived for enums: each variant is one kind of child",
            ));
        }
    };

    let mut variants = Vec::new();
    let mut srcs: Vec<(String, Span)> = Vec::new();
    let mut children = Vec::new();
    for variant in &data.variants {
        let mut child = Child::default();
        for attr in &variant.attrs {
            if attr.path().is_ident("child") {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("src") || meta.path.is_ident("rename") {
                        child.rename = Some(meta.value()?.parse()?);
                    } else if meta.path.is_ident("output") {
                        child.output = Some(meta.value()?.parse()?);
                    } else if meta.path.is_ident("snapshot") {
                        child.snapshot = Some(meta.value()?.parse()?);
                    } else if meta.path.is_ident("error") {
                        child.error = Some(meta.value()?.parse()?);
                    } else {
                        return Err(meta.error(
                            "unknown `child` attribute; expected `src = \"...\"`, `output = Type`, `snapshot = Type` or `error = Type`",
                        ));
                    }
                    Ok(())
                })?;
            } else if attr.path().is_ident("children") {
                return Err(syn::Error::new_spanned(
                    attr,
                    "`children` goes on the enum; use `child` on a variant",
                ));
            }
        }
        let ident = &variant.ident;
        let (src, span) = match &child.rename {
            Some(lit) => (lit.value(), lit.span()),
            None => {
                let base = ident.unraw().to_string();
                let src = match rename_all {
                    Some(rule) => rule.apply(&base),
                    None => base,
                };
                (src, ident.span())
            }
        };
        if src.is_empty() {
            return Err(syn::Error::new(
                span,
                "a child source name must not be empty",
            ));
        }
        if let Some((_, prev)) = data
            .variants
            .iter()
            .zip(&srcs)
            .find(|(_, (n, _))| *n == src)
            .map(|(v, s)| (s, &v.ident))
        {
            return Err(syn::Error::new(
                span,
                format!("duplicate child source {src:?}, also used by variant `{prev}`"),
            ));
        }
        variants.push(ident);
        srcs.push((src, span));
        children.push(child);
    }

    let name = &input.ident;
    let vis = &input.vis;
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "`Children` cannot be derived for generic enums",
        ));
    }

    // One generated enum per declared type: a variant for each child kind
    // that declares it.
    let side = |what: &str, pick: fn(&Child) -> Option<&Type>| {
        let ty = format_ident!("{}{}", name, what);
        let (vs, ts): (Vec<_>, Vec<_>) = variants
            .iter()
            .zip(&children)
            .filter_map(|(v, c)| pick(c).map(|t| (*v, t)))
            .unzip();
        let lower = what.to_lowercase();
        let enum_doc = doc(format!(
            "The {lower} of a [`{name}`] child, by kind. Generated by `#[derive(Children)]`."
        ));
        let var_docs: Vec<_> = vs
            .iter()
            .map(|v| doc(format!("The {lower} of a `{v}` child.")))
            .collect();
        (
            ty.clone(),
            quote! {
                #enum_doc
                #[derive(::core::clone::Clone, ::core::fmt::Debug)]
                #vis enum #ty {
                    #( #var_docs #vs(#ts), )*
                }
            },
        )
    };
    let (output, output_enum) = side("Output", |c| c.output.as_ref());
    let (snapshot, snapshot_enum) = side("Snapshot", |c| c.snapshot.as_ref());
    let (_, error_enum) = side("Error", |c| c.error.as_ref());
    let srcs: Vec<_> = srcs.iter().map(|(s, _)| s).collect();

    Ok(quote! {
        #output_enum
        #snapshot_enum
        #error_enum

        #[automatically_derived]
        impl #krate::Children for #name
        where
            Self: ::core::clone::Clone,
        {
            type Output = #output;
            type Snapshot = #snapshot;
            type Message = #message;

            #[inline]
            fn src(&self) -> &str {
                match *self { #( Self::#variants { .. } => #srcs, )* }
            }
        }
    })
}
