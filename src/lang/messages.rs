//! The English text that the framework translates, besides the validation messages.
//! `tests::lang_messages` checks these lists against the framework's source and views.

pub(crate) const TEXTS: &[&str] = &[
    "All rights reserved.",
    "If the button doesn't work, paste this URL into your browser:",
    "Next",
    "Previous",
    "Reset password",
    "Reset your password",
    "The given data was invalid.",
    "The provided password is incorrect.",
    "The provided two-factor authentication code was invalid.",
    "These credentials do not match our records.",
    "This link expires in :minutes minutes. If you didn't ask to reset your password, you can ignore this email.",
    "This link expires in :minutes minutes. If you didn't create an account, you can ignore this email.",
    "This password reset token is invalid.",
    "Use the button below to verify the email address for your :app account.",
    "Verify email address",
    "Verify your email address",
    "We received a request to reset the password for your :app account. Use the button below to choose a new password.",
    "Your login has expired. Please log in again.",
];

/// The plural text of each message that depends on a count.
pub(crate) const PLURALS: &[&str] = &[
    "(and :count more errors)",
    "Too many attempts. Please try again in :seconds seconds.",
    "Too many login attempts. Please try again in :seconds seconds.",
];
