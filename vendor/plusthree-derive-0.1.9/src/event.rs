use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::{Data, DeriveInput, LitStr, parse_quote};

use crate::case::{RULES, RenameRule};
use crate::{doc, parse_crate_path};

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let mut krate: syn::Path = parse_quote!(::plusthree);
    let mut rename_all = None;
    for attr in &input.attrs {
        if attr.path().is_ident("event") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("crate") {
                    krate = parse_crate_path(&meta)?;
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
                } else if meta.path.is_ident("rename") {
                    return Err(meta.error(
                        "`rename` goes on a variant; use `rename_all` to rename every variant",
                    ));
                } else {
                    return Err(meta.error(
                        "unknown `event` attribute; expected `rename_all = \"...\"` or `crate = \"path\"`",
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
                "`Event` can only be derived for enums: each variant is one event",
            ));
        }
        Data::Union(data) => {
            return Err(syn::Error::new(
                data.union_token.span,
                "`Event` can only be derived for enums: each variant is one event",
            ));
        }
    };

    let mut variants = Vec::new();
    let mut docs = Vec::new();
    let mut names: Vec<(String, Span)> = Vec::new();
    for variant in &data.variants {
        let mut rename = None;
        for attr in &variant.attrs {
            if attr.path().is_ident("event") {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("rename") {
                        rename = Some(meta.value()?.parse::<LitStr>()?);
                        Ok(())
                    } else if meta.path.is_ident("rename_all") || meta.path.is_ident("crate") {
                        Err(meta.error("this attribute goes on the enum, not on a variant"))
                    } else {
                        Err(meta.error("unknown `event` attribute; expected `rename = \"...\"`"))
                    }
                })?;
            }
        }
        let ident = &variant.ident;
        let (name, span) = match &rename {
            Some(lit) => (lit.value(), lit.span()),
            None => {
                let base = ident.unraw().to_string();
                let name = match rename_all {
                    Some(rule) => rule.apply(&base),
                    None => base,
                };
                (name, ident.span())
            }
        };
        if name.is_empty() || name.contains('*') {
            return Err(syn::Error::new(
                span,
                format!(
                    "invalid event name {name:?}: names must be non-empty and contain no `*`, which marks wildcards"
                ),
            ));
        }
        if let Some(prev) = data
            .variants
            .iter()
            .zip(&names)
            .find(|(_, (n, _))| *n == name)
        {
            return Err(syn::Error::new(
                span,
                format!(
                    "duplicate event name {name:?}, also used by variant `{}`",
                    prev.0.ident
                ),
            ));
        }
        let variant_docs: Vec<_> = variant
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("doc"))
            .collect();
        docs.push(if variant_docs.is_empty() {
            doc(format!("The `{name}` event."))
        } else {
            quote!(#(#variant_docs)*)
        });
        variants.push(ident);
        names.push((name, span));
    }

    let name = &input.ident;
    let kind = format_ident!("{}Kind", name);
    let vis = &input.vis;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let mut where_clause = where_clause.cloned().unwrap_or_else(|| parse_quote!(where));
    where_clause
        .predicates
        .push(parse_quote!(Self: ::core::clone::Clone));
    let names: Vec<_> = names.iter().map(|(n, _)| n).collect();
    let indices = 0..variants.len();
    let count = variants.len();
    let kind_doc = doc(format!(
        "The variants of [`{name}`] without their fields. Generated by `#[derive(Event)]`."
    ));

    Ok(quote! {
        #kind_doc
        #[derive(
            ::core::clone::Clone, ::core::marker::Copy, ::core::cmp::PartialEq, ::core::cmp::Eq,
            ::core::cmp::PartialOrd, ::core::cmp::Ord, ::core::hash::Hash, ::core::fmt::Debug,
        )]
        #vis enum #kind {
            #( #docs #variants, )*
        }

        #[allow(dead_code)]
        impl #kind {
            /// Every kind, in declaration order.
            pub const ALL: [Self; #count] = [ #( Self::#variants, )* ];

            /// The event name.
            #[inline]
            pub const fn name(self) -> &'static str {
                match self { #( Self::#variants => #names, )* }
            }

            /// The declaration index, which is also the index into `Event::NAMES`.
            #[inline]
            pub const fn index(self) -> usize {
                match self { #( Self::#variants => #indices, )* }
            }
        }

        #[automatically_derived]
        impl #impl_generics #krate::Event for #name #ty_generics #where_clause {
            const NAMES: &'static [&'static str] = &[ #( #names, )* ];

            #[inline]
            fn name(&self) -> &str {
                #krate::EventKinds::kind(self).name()
            }

            #[inline]
            fn index(&self) -> ::core::option::Option<usize> {
                ::core::option::Option::Some(#krate::EventKinds::kind(self).index())
            }
        }

        #[automatically_derived]
        impl #impl_generics #krate::EventKinds for #name #ty_generics #where_clause {
            type Kind = #kind;

            #[inline]
            fn kind(&self) -> #kind {
                match *self { #( Self::#variants { .. } => #kind::#variants, )* }
            }

            #[inline]
            fn kind_index(kind: #kind) -> usize {
                kind.index()
            }

            #[inline]
            fn kind_name(kind: #kind) -> &'static str {
                kind.name()
            }
        }
    })
}
