//! The trait that `#[derive(laravel::Enum)]` implements.

/// A fieldless enum whose variants are known, implemented by `#[derive(laravel::Enum)]`.
///
/// Bound a generic function by it to work with any such enum, such as to build a select field's
/// options:
///
/// ```
/// use std::fmt::Display;
///
/// fn labels<E: laravel::Enum + Display>() -> Vec<String> {
///     E::VARIANTS.iter().map(ToString::to_string).collect()
/// }
///
/// #[derive(serde::Serialize, serde::Deserialize, laravel::Enum)]
/// enum Status { Pending, OnHold }
///
/// impl Display for Status {
///     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
///         f.write_str(match self { Status::Pending => "Pending", Status::OnHold => "On hold" })
///     }
/// }
///
/// assert_eq!(labels::<Status>(), ["Pending", "On hold"]);
/// ```
pub trait Enum: Sized + 'static {
    /// Every variant of the enum, in declaration order.
    const VARIANTS: &'static [Self];
}
