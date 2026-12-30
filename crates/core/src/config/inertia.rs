//! The `inertia` configuration section.

use super::Section;

/// Inertia server-side rendering and DevTools.
///
/// [`Inertia::from_env`] reads the section from the environment. Needs the `inertia` feature.
#[derive(Debug, Clone, PartialEq, Eq, Section)]
pub struct Inertia {
    /// Whether pages are rendered on the server. While the Vite dev server runs, Vite renders
    /// them. Otherwise, `bootstrap/ssr/app.js` renders them.
    #[env("INERTIA_SSR", default = false)]
    pub ssr: bool,
    /// Whether to record Inertia requests for DevTools in the local environment on loopback.
    #[env("INERTIA_DEVTOOLS_ENABLED", default = false)]
    pub devtools: bool,
    /// Hosts besides loopback, separated by commas, that DevTools also records in the local
    /// environment, such as a tunnel's or a remote development environment's. `*.example.com`
    /// matches every subdomain of `example.com`.
    #[env("INERTIA_DEVTOOLS_HOSTS", separator = ",")]
    pub devtools_hosts: Vec<String>,
}
