use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Fields, parse_quote};

use crate::parse_crate_path;

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let mut krate: syn::Path = parse_quote!(::plusthree);
    for attr in &input.attrs {
        if attr.path().is_ident("variant_name") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("crate") {
                    krate = parse_crate_path(&meta)?;
                    Ok(())
                } else {
                    Err(meta.error("unknown `variant_name` attribute; expected `crate = \"path\"`"))
                }
            })?;
        }
    }

    let data = match &input.data {
        Data::Enum(data) => data,
        Data::Struct(data) => {
            return Err(syn::Error::new(
                data.struct_token.span,
                "`VariantName` can only be derived for enums",
            ));
        }
        Data::Union(data) => {
            return Err(syn::Error::new(
                data.union_token.span,
                "`VariantName` can only be derived for enums",
            ));
        }
    };

    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let arms = data.variants.iter().map(|v| {
        let ident = &v.ident;
        let label = syn::ext::IdentExt::unraw(ident).to_string();
        // Never bind the data: only the variant is named.
        let pattern = match &v.fields {
            Fields::Named(_) => quote!(Self::#ident { .. }),
            Fields::Unnamed(_) => quote!(Self::#ident(..)),
            Fields::Unit => quote!(Self::#ident),
        };
        quote!(#pattern => #label,)
    });

    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #krate::VariantName for #name #ty_generics #where_clause {
            #[inline]
            fn variant_name(&self) -> &'static str {
                match *self {
                    #(#arms)*
                }
            }
        }
    })
}
