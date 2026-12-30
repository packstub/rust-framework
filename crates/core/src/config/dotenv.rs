use std::io;
use std::path::Path;

/// Parses a `.env` file's contents into its assignments, in order.
///
/// # Errors
///
/// Returns an error for a syntax mistake. The error names the line number and the variable, but
/// never includes the line's text, which may hold secrets.
pub fn parse(contents: &str) -> Result<Vec<(String, String)>, String> {
    // dotenvy skips the byte order mark only when loading, not when iterating...
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);

    dotenvy::from_read_iter(contents.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|error| match error {
            dotenvy::Error::LineParse(text, _) => invalid_line(contents, &text),
            error => error.to_string(),
        })
}

fn invalid_line(contents: &str, text: &str) -> String {
    let Some(at) = contents.find(text) else {
        return "a line is invalid".to_owned();
    };
    let start = contents[..at].rfind('\n').map_or(0, |newline| newline + 1);
    let number = contents[..start].matches('\n').count() + 1;
    let line = contents[start..].lines().next().unwrap_or_default().trim_start();
    let name = line.find('=').and_then(|equals| {
        let assignment = &line[..=equals];
        dotenvy::from_read_iter(assignment.as_bytes()).next()?.ok()
    });

    match name {
        Some((name, _)) => format!("line {number} (`{name}`) is invalid"),
        None => format!("line {number} is invalid"),
    }
}

pub fn value<'a>(vars: &'a [(String, String)], key: &str) -> Option<&'a str> {
    vars.iter()
        .find_map(|(name, value)| (name == key).then_some(value.as_str()))
}

pub fn assigns(line: &str, key: &str) -> bool {
    matches!(parse(line).as_deref(), Ok([(name, _)]) if name == key)
}

pub fn read(path: &Path) -> Result<Option<Vec<(String, String)>>, String> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("`{}` can't be read: {error}", path.display())),
    };

    parse(&contents)
        .map(Some)
        .map_err(|error| format!("`{}`: {error}", path.display()))
}

/// Loads a `.env` file's variables into the process's environment, without replacing variables
/// that are already set. When the file assigns a variable more than once, the first assignment
/// wins, as it does when [`Env`](super::Env) reads `.env`.
///
/// # Safety
///
/// `set_var` is `unsafe` in Rust 2024 because C code on another thread may read the environment
/// without a lock. Call `export` only while no other thread can read or write the environment,
/// such as before the async runtime and the logging thread start.
pub unsafe fn export(vars: &[(String, String)]) {
    for (key, value) in vars {
        if std::env::var_os(key).is_none() {
            // SAFETY: the caller guarantees no other thread reads or writes the environment...
            unsafe { std::env::set_var(key, value) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_dotenvy_accepts() {
        let vars = parse("\u{feff}APP_NAME=Laravel\nexport APP_KEY=one\n  APP_KEY = two\n# APP_KEY=three\n").unwrap();

        assert_eq!(value(&vars, "APP_NAME"), Some("Laravel"));
        assert_eq!(value(&vars, "APP_KEY"), Some("one"));
    }

    #[test]
    fn lines_assign_variables_however_theyre_written() {
        for line in [
            "APP_KEY=",
            "export APP_KEY=base64:x",
            "APP_KEY = \"x\"",
            "\u{feff}APP_KEY=x",
        ] {
            assert!(assigns(line, "APP_KEY"), "{line}");
        }
        for line in ["# APP_KEY=x", "APP_KEYS=x", "APP_NAME=APP_KEY", ""] {
            assert!(!assigns(line, "APP_KEY"), "{line}");
        }
    }

    #[test]
    fn mistakes_name_the_line_and_variable_without_the_values() {
        for (contents, expected) in [
            (
                "APP_NAME=Laravel\nMAIL_PASSWORD=hunter2 secret\nAPP_KEY=base64:secret\n",
                "line 2 (`MAIL_PASSWORD`) is invalid",
            ),
            (
                "APP_NAME=Laravel\n\nexport APP_KEY=\"base64:secret\nDB_PASSWORD=secret\n",
                "line 3 (`APP_KEY`) is invalid",
            ),
        ] {
            let message = parse(contents).unwrap_err();

            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("secret"), "{message}");
        }
    }

    #[test]
    fn malformed_assignments_do_not_print_the_line_as_a_variable_name() {
        for line in ["MAIL_PASSWORD sesame", "MAIL_PASSWORD sesame=tail"] {
            assert_eq!(parse(line).unwrap_err(), "line 1 is invalid");
        }
    }

    #[test]
    fn missing_files_are_fine() {
        assert!(matches!(read(Path::new("/nonexistent/.env")), Ok(None)));
    }
}
