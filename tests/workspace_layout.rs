//! The framework's crates stay in step with each other. Each feature reaches every crate that has
//! it, and each crate re-exports the modules of the crates it depends on, so `crate::queue::…` and
//! the macros' `::laravel::queue::…` resolve in every crate.
//! The dependencies between the packages are listed here too, so that a new one, which makes a
//! clean build wait, is a deliberate change.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

#[test]
fn a_feature_enables_itself_in_every_internal_crate_that_has_it() {
    let workspace = Workspace::read();
    let mut missing = Vec::new();
    for package in workspace.packages.values() {
        for (feature, enables) in &package.features {
            for (rename, dependency) in &package.internal {
                let forwarded = format!("{rename}/{feature}");
                // An optional crate takes the feature with `rename?/feature`, which doesn't enable the crate itself...
                let optional = format!("{rename}?/{feature}");
                if workspace.packages[dependency].features.contains_key(feature)
                    && !enables.contains(&forwarded)
                    && !enables.contains(&optional)
                {
                    missing.push(format!(
                        "add \"{forwarded}\" to `{feature} = [..]` in {}",
                        package.manifest.display()
                    ));
                }
            }
        }
    }

    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

#[test]
fn a_crate_re_exports_each_module_of_the_crates_it_depends_on() {
    let workspace = Workspace::read();
    let mut problems = Vec::new();
    for package in workspace.internal() {
        let dependencies: BTreeSet<&str> = package.internal.values().map(String::as_str).collect();
        if matches!(package.name.as_str(), CORE | "laravel-rust-inflector") {
            continue;
        }
        if !package.globs.contains(CORE) {
            problems.push(format!("add `pub use laravel_core::*;` to {}", package.root.display()));
        }

        let below: BTreeSet<&String> = dependencies
            .iter()
            .filter(|dependency| **dependency != CORE)
            .flat_map(|dependency| &workspace.packages[*dependency].modules)
            .collect();
        for module in below {
            if package.modules.contains(module) {
                continue;
            }
            let holder = workspace.highest(module, &dependencies);
            let line = format!("pub use {}::{module};", holder.replace("laravel-rust-", "laravel_"));
            match package.re_exports.get(module) {
                Some(from) if from == holder => {}
                Some(from) => problems.push(format!(
                    "{} re-exports `{module}` from `{from}`, but `{holder}` is the highest crate that defines it: write `{line}`",
                    package.root.display()
                )),
                None => problems.push(format!("add `{line}` to {}", package.root.display())),
            }
        }
    }

    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn crates_that_define_the_same_module_depend_on_each_other() {
    let workspace = Workspace::read();
    let mut holders: BTreeMap<&String, Vec<&Package>> = BTreeMap::new();
    for package in workspace.internal() {
        for module in &package.modules {
            holders.entry(module).or_default().push(package);
        }
    }

    let mut unordered = Vec::new();
    for (module, mut packages) in holders {
        packages.sort_by_key(|package| workspace.below(&package.name).len());
        for pair in packages.windows(2) {
            if !workspace.below(&pair[1].name).contains(pair[0].name.as_str()) {
                unordered.push(format!(
                    "`{}` and `{}` both define the module `{module}`, so one must depend on the other and re-export its items",
                    pair[0].name, pair[1].name
                ));
            }
        }
    }

    assert!(unordered.is_empty(), "{}", unordered.join("\n"));
}

/// The packages of the framework that each package depends on directly. A clean build compiles a
/// package only after the packages it depends on, so each line here is a wait. The build is fast
/// because database and HTTP don't depend on each other, and the services above them compile side
/// by side.
const GRAPH: &[(&str, &[&str])] = &[
    ("laravel-rust-macro-support", &[]),
    ("laravel-rust-macros", &["laravel-rust-macro-support"]),
    ("laravel-rust-database-macros", &["laravel-rust-macro-support"]),
    ("laravel-rust-http-macros", &["laravel-rust-macro-support"]),
    (
        "laravel-rust-model-macros",
        &["laravel-rust-inflector", "laravel-rust-macro-support"],
    ),
    ("laravel-rust-queue-macros", &["laravel-rust-macro-support"]),
    ("laravel-rust-validation-macros", &["laravel-rust-macro-support"]),
    ("laravel-rust-ai-macros", &["laravel-rust-macro-support"]),
    ("laravel-rust-inflector", &[]),
    ("laravel-rust-core", &["laravel-rust-inflector", "laravel-rust-macros"]),
    ("laravel-rust-redis", &["laravel-rust-core"]),
    ("laravel-rust-cache", &["laravel-rust-core", "laravel-rust-redis"]),
    ("laravel-rust-client", &["laravel-rust-core"]),
    ("laravel-rust-reverb", &["laravel-rust-console", "laravel-rust-core"]),
    (
        "laravel-rust-console",
        &["laravel-rust-cache", "laravel-rust-core", "laravel-rust-macros"],
    ),
    (
        "laravel-rust-database",
        &["laravel-rust-core", "laravel-rust-database-macros"],
    ),
    (
        "laravel-rust-http",
        &[
            "laravel-rust-cache",
            "laravel-rust-client",
            "laravel-rust-core",
            "laravel-rust-http-macros",
            "laravel-rust-macros",
            "laravel-rust-redis",
        ],
    ),
    (
        "laravel-rust-queue",
        &[
            "laravel-rust-cache",
            "laravel-rust-client",
            "laravel-rust-console",
            "laravel-rust-core",
            "laravel-rust-database",
            "laravel-rust-queue-macros",
            "laravel-rust-redis",
        ],
    ),
    (
        "laravel-rust-events",
        &[
            "laravel-rust-core",
            "laravel-rust-database",
            "laravel-rust-http",
            "laravel-rust-queue",
            "laravel-rust-queue-macros",
        ],
    ),
    (
        "laravel-rust-feature",
        &[
            "laravel-rust-core",
            "laravel-rust-database",
            "laravel-rust-http",
            "laravel-rust-macros",
        ],
    ),
    (
        "laravel-rust-notifications",
        &[
            "laravel-rust-core",
            "laravel-rust-http",
            "laravel-rust-queue",
            "laravel-rust-queue-macros",
        ],
    ),
    (
        "laravel-rust-search",
        &[
            "laravel-rust-cache",
            "laravel-rust-client",
            "laravel-rust-console",
            "laravel-rust-core",
            "laravel-rust-database",
            "laravel-rust-events",
            "laravel-rust-queue",
        ],
    ),
    (
        "laravel-rust-ai",
        &[
            "laravel-rust-ai-macros",
            "laravel-rust-cache",
            "laravel-rust-client",
            "laravel-rust-core",
            "laravel-rust-database",
            "laravel-rust-events",
            "laravel-rust-http",
        ],
    ),
    (
        "laravel-rust-schedule",
        &[
            "laravel-rust-cache",
            "laravel-rust-console",
            "laravel-rust-core",
            "laravel-rust-events",
            "laravel-rust-macros",
            "laravel-rust-queue",
        ],
    ),
    (
        "laravel-rust-workflow",
        &[
            "laravel-rust-console",
            "laravel-rust-core",
            "laravel-rust-database",
            "laravel-rust-http",
            "laravel-rust-queue",
            "laravel-rust-queue-macros",
        ],
    ),
    (
        "laravel-rust",
        &[
            "laravel-rust-ai",
            "laravel-rust-cache",
            "laravel-rust-client",
            "laravel-rust-console",
            "laravel-rust-core",
            "laravel-rust-database",
            "laravel-rust-database-macros",
            "laravel-rust-events",
            "laravel-rust-feature",
            "laravel-rust-http",
            "laravel-rust-http-macros",
            "laravel-rust-macros",
            "laravel-rust-model-macros",
            "laravel-rust-notifications",
            "laravel-rust-queue",
            "laravel-rust-queue-macros",
            "laravel-rust-redis",
            "laravel-rust-reverb",
            "laravel-rust-schedule",
            "laravel-rust-search",
            "laravel-rust-validation-macros",
            "laravel-rust-workflow",
        ],
    ),
];

#[test]
fn packages_depend_only_on_the_packages_the_graph_lists() {
    let expected: BTreeMap<&str, BTreeSet<&str>> = GRAPH
        .iter()
        .map(|(package, dependencies)| (*package, dependencies.iter().copied().collect()))
        .collect();
    let actual = dependencies();

    let mut problems = Vec::new();
    for (package, dependencies) in &actual {
        let Some(listed) = expected.get(package.as_str()) else {
            problems.push(format!("add `{package}` and its dependencies to `GRAPH`"));
            continue;
        };
        for dependency in dependencies {
            if !listed.contains(dependency.as_str()) {
                problems.push(format!(
                    "`{package}` now depends on `{dependency}`, so a clean build compiles it after `{dependency}`. \
                     Remove the dependency, or add it to `GRAPH` when the wait is intended"
                ));
            }
        }
        for dependency in listed {
            if !dependencies.contains(*dependency) {
                problems.push(format!(
                    "`{package}` no longer depends on `{dependency}`: remove it from `GRAPH`"
                ));
            }
        }
    }
    for package in expected.keys() {
        if !actual.contains_key(*package) {
            problems.push(format!("`{package}` is gone: remove it from `GRAPH`"));
        }
    }

    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// How many methods, fields, and associated items of each internal crate are `#[doc(hidden)]`
/// without a `__` name: the members that only the framework's crates use.
///
/// A crate can't hide a member of a type that `laravel` exports from applications, so an
/// application can call these. Each number may only go down. Before you add a member here, put a
/// method in a trait that `laravel` doesn't export, as `context::Internals` is, or write a
/// function beside the type. A member that a macro's output names starts with `__` and isn't
/// counted.
const FRAMEWORK_ONLY_MEMBERS: &[(&str, usize)] = &[
    ("ai", 0),
    ("cache", 0),
    ("client", 5),
    ("console", 4),
    ("core", 3),
    ("database", 11),
    ("events", 0),
    ("feature", 0),
    ("http", 17),
    ("inflector", 0),
    ("notifications", 0),
    ("queue", 3),
    ("redis", 0),
    ("schedule", 0),
    ("search", 0),
    ("workflow", 0),
];

#[test]
fn framework_only_members_of_exported_types_stay_few() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates");
    let mut problems = Vec::new();
    for (name, budget) in FRAMEWORK_ONLY_MEMBERS {
        let members = framework_only_members(&crates.join(name).join("src"));
        if members.len() > *budget {
            problems.push(format!(
                "`crates/{name}` has {} framework-only members, and `FRAMEWORK_ONLY_MEMBERS` allows {budget}. An \
                 application can call a hidden member, so move the new one to a trait that `laravel` doesn't export, \
                 or to a function. They are:\n  {}",
                members.len(),
                members.join("\n  ")
            ));
        }
        if members.len() < *budget {
            problems.push(format!(
                "`crates/{name}` has {} framework-only members: lower its number in `FRAMEWORK_ONLY_MEMBERS` from \
                 {budget}",
                members.len()
            ));
        }
    }

    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The `#[doc(hidden)]` members under `directory` whose names don't start with `__`, each as its
/// file and declaration.
fn framework_only_members(directory: &Path) -> Vec<String> {
    let mut members = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(directory)
        .expect("a source directory")
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            members.extend(framework_only_members(&path));
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }

        let source = std::fs::read_to_string(&path).expect("a source file");
        let lines: Vec<&str> = source.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            // A member is indented. An item of the crate isn't, and the facade decides who sees it...
            if line.trim() != "#[doc(hidden)]" || !line.starts_with(' ') {
                continue;
            }
            let declaration = lines[index + 1..]
                .iter()
                .map(|line| line.trim())
                .find(|line| !line.is_empty() && !line.starts_with("#[") && !line.starts_with("//"))
                .unwrap_or_default();
            let name = declaration
                .split(|character: char| !character.is_alphanumeric() && character != '_')
                .find(|word| {
                    !matches!(
                        *word,
                        "" | "pub" | "crate" | "super" | "const" | "async" | "unsafe" | "fn" | "type" | "mod" | "use"
                    )
                })
                .unwrap_or_default();
            if !name.starts_with("__") {
                members.push(format!(
                    "{}: {declaration}",
                    path.strip_prefix(env!("CARGO_MANIFEST_DIR"))
                        .expect("a file in the repository")
                        .display()
                ));
            }
        }
    }

    members
}

#[test]
fn every_package_carries_the_license() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"));
    let license = std::fs::read_to_string(repository.join("LICENSE.md")).expect("the repository's license");
    let missing: Vec<String> = metadata(repository)["packages"]
        .as_array()
        .expect("`cargo metadata` lists the packages")
        .iter()
        .map(|package| {
            Path::new(package["manifest_path"].as_str().expect("a manifest's path")).with_file_name("LICENSE.md")
        })
        .filter(|copy| std::fs::read_to_string(copy).ok().as_ref() != Some(&license))
        .map(|copy| {
            format!(
                "cp LICENSE.md {}",
                copy.strip_prefix(repository)
                    .expect("a crate in the repository")
                    .display()
            )
        })
        .collect();

    assert!(
        missing.is_empty(),
        "a crate's package holds only its own directory, so each crate needs a copy of the license:\n{}",
        missing.join("\n")
    );
}

/// Each package of the repository, with the repository's packages that it depends on outside tests.
fn dependencies() -> BTreeMap<String, BTreeSet<String>> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"));

    metadata(repository)["packages"]
        .as_array()
        .expect("`cargo metadata` lists the packages")
        .iter()
        .map(|package| {
            let dependencies = dependencies_under(package, repository)
                .map(|dependency| dependency["name"].as_str().expect("a dependency's name").to_owned())
                .collect();

            (
                package["name"].as_str().expect("a package's name").to_owned(),
                dependencies,
            )
        })
        .collect()
}

fn dependencies_under<'a>(package: &'a Value, directory: &Path) -> impl Iterator<Item = &'a Value> {
    package["dependencies"]
        .as_array()
        .expect("a package's dependencies")
        .iter()
        .filter(|dependency| dependency["kind"].is_null())
        .filter(move |dependency| {
            dependency["path"]
                .as_str()
                .is_some_and(|path| Path::new(path).starts_with(directory))
        })
}

fn metadata(repository: &Path) -> Value {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--offline", "--format-version", "1"])
        .current_dir(repository)
        .output()
        .expect("`cargo metadata` runs");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    serde_json::from_slice(&output.stdout).expect("`cargo metadata` prints JSON")
}

const CORE: &str = "laravel-rust-core";

/// The root package and the crates in `crates/`, as `cargo metadata` and their `lib.rs` describe
/// them.
struct Workspace {
    packages: BTreeMap<String, Package>,
}

struct Package {
    name: String,
    /// The crate's `Cargo.toml`, from the repository's root.
    manifest: PathBuf,
    /// The crate's `src/lib.rs`, from the repository's root.
    root: PathBuf,
    features: BTreeMap<String, Vec<String>>,
    /// The internal crates this one depends on: the name its code uses, such as `laravel_core`,
    /// and the package's name, such as `laravel-rust-core`.
    internal: BTreeMap<String, String>,
    /// The modules the crate defines with `pub mod`.
    modules: BTreeSet<String>,
    /// The modules the crate re-exports with `pub use laravel_<crate>::<module>;`, and the
    /// package each comes from.
    re_exports: BTreeMap<String, String>,
    /// The packages the crate re-exports whole, with `pub use laravel_<crate>::*;`.
    globs: BTreeSet<String>,
}

impl Workspace {
    fn read() -> Self {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"));
        let metadata = metadata(repository);

        let crates = repository.join("crates");
        let packages = metadata["packages"]
            .as_array()
            .expect("`cargo metadata` lists the packages")
            .iter()
            .filter(|package| {
                let manifest = Path::new(package["manifest_path"].as_str().expect("a manifest's path"));
                manifest.starts_with(&crates) || manifest.parent() == Some(repository)
            })
            .map(|package| Package::read(package, repository))
            .map(|package| (package.name.clone(), package))
            .collect();

        Self { packages }
    }

    /// The crates in `crates/`, without the root package.
    fn internal(&self) -> impl Iterator<Item = &Package> {
        self.packages
            .values()
            .filter(|package| package.name != env!("CARGO_PKG_NAME"))
    }

    /// Every internal crate that `package` depends on, directly or through another crate.
    fn below(&self, package: &str) -> BTreeSet<&str> {
        let mut below = BTreeSet::new();
        for dependency in self.packages[package].internal.values() {
            below.insert(dependency.as_str());
            below.extend(self.below(dependency));
        }

        below
    }

    /// The crate among `dependencies` that defines `module` and depends on the others that do.
    fn highest<'a>(&self, module: &str, dependencies: &BTreeSet<&'a str>) -> &'a str {
        dependencies
            .iter()
            .filter(|dependency| self.packages[**dependency].modules.contains(module))
            .max_by_key(|dependency| self.below(dependency).len())
            .expect("a dependency defines the module")
    }
}

impl Package {
    fn read(package: &Value, repository: &Path) -> Self {
        let text = |value: &Value| value.as_str().expect("a string").to_owned();
        let manifest = PathBuf::from(text(&package["manifest_path"]));
        let source = std::fs::read_to_string(manifest.with_file_name("src/lib.rs")).unwrap_or_default();
        let manifest = manifest
            .strip_prefix(repository)
            .expect("a manifest in the repository")
            .to_owned();
        let root = manifest.with_file_name("src/lib.rs");

        let features = package["features"]
            .as_object()
            .expect("a package's features")
            .iter()
            .map(|(feature, enables)| {
                let enables = enables.as_array().expect("what a feature enables");
                (feature.clone(), enables.iter().map(text).collect())
            })
            .collect();
        let internal = dependencies_under(package, &repository.join("crates"))
            .map(|dependency| (text(&dependency["rename"]), text(&dependency["name"])))
            .collect();

        let (mut modules, mut re_exports, mut globs) = (BTreeSet::new(), BTreeMap::new(), BTreeSet::new());
        for line in source.lines() {
            if let Some(module) = line.strip_prefix("pub mod ").and_then(|rest| rest.strip_suffix(';')) {
                modules.insert(module.to_owned());
            }
            let re_export = line
                .strip_prefix("pub use laravel_")
                .and_then(|rest| rest.strip_suffix(';'));
            if let Some((from, item)) = re_export.and_then(|path| path.split_once("::")) {
                let from = format!("laravel-rust-{from}");
                if item == "*" {
                    globs.insert(from);
                } else {
                    re_exports.insert(item.to_owned(), from);
                }
            }
        }

        Self {
            name: text(&package["name"]),
            manifest,
            root,
            features,
            internal,
            modules,
            re_exports,
            globs,
        }
    }
}
