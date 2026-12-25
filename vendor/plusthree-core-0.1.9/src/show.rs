//! What inspection may show of a machine's values without the host writing
//! code for each: an enum by its variant name ([`VariantName`]), and the
//! context fields marked `#[context(show)]` ([`Context::show_fields`]).
//! The kernel never calls these.

use alloc::string::String;
use alloc::sync::Arc;
use core::time::Duration;

#[cfg(doc)]
use crate::Context;

/// Names a value by its enum variant, never by the data it holds.
///
/// `#[derive(VariantName)]` implements it for an enum: `Fx::Send { body }`
/// is named `"Send"`. Inspection uses it to name a machine's effects, and a
/// context field of such a type shows as its variant name.
pub trait VariantName {
    /// The name of the variant `self` is.
    fn variant_name(&self) -> &'static str;
}

/// A context field as inspection shows it, made by [`ShowField`].
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum FieldValue<'a> {
    /// No value, such as `None`.
    Null,
    /// A flag.
    Bool(bool),
    /// An unsigned number, a count or a duration in milliseconds.
    U64(u64),
    /// A signed number.
    I64(i64),
    /// A float.
    F64(f64),
    /// Text, or an enum's variant name.
    Str(&'a str),
}

/// A type whose values a context field marked `#[context(show)]` can hold.
///
/// Flags, numbers, durations (in milliseconds), text and `Option`s of
/// those show as they are, and a [`VariantName`] enum by its variant name.
/// For anything else, mark the field `#[context(show_with = path)]`, with a
/// function from the field to one of these, such as `Option::is_some`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be shown as a context field",
    label = "marked `#[context(show)]`",
    note = "shown fields hold flags, numbers, durations, text, `Option`s of those, or `#[derive(VariantName)]` enums; \
            use `#[context(show_with = path)]` to show a function of the field, such as `Option::is_some`"
)]
pub trait ShowField {
    /// The value as inspection shows it.
    fn show_field(&self) -> FieldValue<'_>;
}

impl<T: VariantName + ?Sized> ShowField for T {
    fn show_field(&self) -> FieldValue<'_> {
        FieldValue::Str(self.variant_name())
    }
}

impl ShowField for bool {
    fn show_field(&self) -> FieldValue<'_> {
        FieldValue::Bool(*self)
    }
}

macro_rules! numbers {
    ($variant:ident: $($t:ty),*) => {$(
        impl ShowField for $t {
            fn show_field(&self) -> FieldValue<'_> {
                FieldValue::$variant((*self).into())
            }
        }
    )*};
}
numbers!(U64: u8, u16, u32, u64);
numbers!(I64: i8, i16, i32, i64);
numbers!(F64: f32, f64);

impl ShowField for usize {
    fn show_field(&self) -> FieldValue<'_> {
        FieldValue::U64(*self as u64)
    }
}

impl ShowField for isize {
    fn show_field(&self) -> FieldValue<'_> {
        FieldValue::I64(*self as i64)
    }
}

impl ShowField for Duration {
    fn show_field(&self) -> FieldValue<'_> {
        FieldValue::U64(u64::try_from(self.as_millis()).unwrap_or(u64::MAX))
    }
}

impl ShowField for str {
    fn show_field(&self) -> FieldValue<'_> {
        FieldValue::Str(self)
    }
}

impl ShowField for String {
    fn show_field(&self) -> FieldValue<'_> {
        FieldValue::Str(self)
    }
}

impl<T: ShowField + ?Sized> ShowField for Arc<T> {
    fn show_field(&self) -> FieldValue<'_> {
        (**self).show_field()
    }
}

impl<T: ShowField> ShowField for Option<T> {
    fn show_field(&self) -> FieldValue<'_> {
        self.as_ref()
            .map_or(FieldValue::Null, ShowField::show_field)
    }
}
