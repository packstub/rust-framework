use std::sync::atomic::{AtomicUsize, Ordering};

use laravel::Application;
use laravel::config::Env;
use laravel::console::{Console, Verbosity, clap};
use laravel::container::Inject;
use laravel::testing::MakesConsoleRequests;

#[derive(Default)]
struct Work(AtomicUsize);

#[derive(clap::Parser)]
#[command(name = "inspect:output")]
struct Inspect {
    #[arg(long, default_value = "normal")]
    expected: String,
    #[arg(long)]
    prompt: bool,
    #[arg(long)]
    fail: bool,
}

#[laravel::console::command]
impl Inspect {
    async fn handle(self, console: &mut Console, work: Inject<Work>) -> laravel::Result<()> {
        let expected = match self.expected.as_str() {
            "quiet" => Verbosity::Quiet,
            "normal" => Verbosity::Normal,
            "verbose" => Verbosity::Verbose,
            "very-verbose" => Verbosity::VeryVerbose,
            "debug" => Verbosity::Debug,
            _ => unreachable!(),
        };
        assert_eq!(console.verbosity(), expected);
        assert_eq!(console.is_quiet(), expected == Verbosity::Quiet);
        assert_eq!(console.is_verbose(), expected >= Verbosity::Verbose);
        assert_eq!(console.is_very_verbose(), expected >= Verbosity::VeryVerbose);
        assert_eq!(console.is_debug(), expected >= Verbosity::Debug);

        if self.prompt {
            let answer = console.ask("Name?").default("Default").await?;
            assert!(matches!(answer.as_str(), "Taylor" | "Default"));
        }
        console.line("result");
        console.markup("<fg=sky-400>markup result</>");
        console.new_line();
        console.info("info\ncontinued");
        console.table(["Column"], [["Cell"]]);
        console.warn("warning");
        console.error("visible error");
        console.success("success");
        console.step("step");
        console.note("Note", "Details");
        console.verbose("verbose detail");
        console.very_verbose("very verbose detail");
        console.debug("debug detail");

        let mut progress = console.progress(1, "manual start")?;
        progress.advance(1);
        progress.finish("manual end")?;
        drop(console.spinner("dropped spinner")?);
        let group = console.progress_group("group start")?;
        group.spinner("child start")?.finish("child end")?;
        group.finish("group end")?;
        let empty = console.progress_group("empty start")?;
        empty.finish("empty end")?;

        let value = console
            .spin("spin", || async {
                work.0.fetch_add(1, Ordering::Relaxed);
                Ok(42)
            })
            .await?;
        assert_eq!(value, 42);
        let values = console
            .progress_each("each", [1, 2, 3], |item, mut progress| {
                let work = work.clone();
                async move {
                    progress.message("item").hint("hint");
                    work.0.fetch_add(1, Ordering::Relaxed);
                    Ok(item * 2)
                }
            })
            .await?;
        assert_eq!(values, [2, 4, 6]);
        if self.fail {
            return Err(std::io::Error::other("Operation failed").into());
        }
        Ok(())
    }
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_services(|services| {
            services.instance(Work::default());
        })
        .with_commands(|commands, _| {
            commands.add::<Inspect>();
        })
        .create()
}

#[tokio::test]
async fn global_flags_select_thresholds_without_command_fields() {
    for (flags, expected, details) in [
        ("", "normal", 0),
        ("-v", "verbose", 1),
        ("--verbose", "verbose", 1),
        ("-vv", "very-verbose", 2),
        ("-v --verbose", "very-verbose", 2),
        ("-vvv", "debug", 3),
        ("-vvvv", "debug", 3),
    ] {
        for command in [
            format!("{flags} inspect:output --expected={expected}"),
            format!("inspect:output --expected={expected} {flags}"),
        ] {
            let application = app();
            let result = application.command(&command).await;
            result.assert_successful();
            assert!(result.output().starts_with("result\nmarkup result\n\n"), "{command}");
            assert!(!result.output().contains("info"), "{command}");
            assert!(result.output().contains("Cell"));
            assert!(result.output().contains('┌'));
            assert!(result.output().contains('│'));
            let stderr = result.error_output();
            assert!(stderr.starts_with("info\ncontinued\nwarning\nvisible error\nsuccess\nstep\nNote\nDetails\n"));
            assert!(!stderr.contains('\x1b'), "{command}");
            let lines: Vec<_> = stderr.lines().collect();
            assert_eq!(lines.contains(&"verbose detail"), details >= 1, "{command}");
            assert_eq!(lines.contains(&"very verbose detail"), details >= 2, "{command}");
            assert_eq!(lines.contains(&"debug detail"), details >= 3, "{command}");
            assert_eq!(
                application
                    .scope(async || { laravel::resolve::<Work>().await.unwrap().0.load(Ordering::Relaxed) })
                    .await,
                4
            );
        }
    }
}

#[tokio::test]
async fn quiet_suppresses_all_ordinary_output_and_progress_but_keeps_errors_and_work() {
    for command in [
        "inspect:output -q --expected=quiet",
        "--quiet inspect:output --expected=quiet",
        "inspect:output --quiet --expected=quiet --fail",
    ] {
        let application = app();
        let result = application.command(command).await;
        result.assert_exit_code(if command.ends_with("--fail") { 1 } else { 0 });
        assert_eq!(result.output(), "");
        assert_eq!(
            result.error_output(),
            if command.ends_with("--fail") {
                "visible error\nOperation failed\n"
            } else {
                "visible error\n"
            }
        );
        assert_eq!(
            application
                .scope(async || { laravel::resolve::<Work>().await.unwrap().0.load(Ordering::Relaxed) })
                .await,
            4
        );
    }
}

#[tokio::test]
async fn quiet_keeps_prompt_interaction_and_can_be_combined_with_no_interaction() {
    app()
        .command("inspect:output -q --expected=quiet --prompt")
        .expects_question("Name?", "Taylor")
        .await
        .assert_successful()
        .assert_asked("Name?");
    app()
        .command("-qn inspect:output --expected=quiet --prompt")
        .await
        .assert_successful()
        .assert_asked("Name?");
    app()
        .command("-nv inspect:output --expected=verbose --prompt")
        .await
        .assert_successful()
        .assert_asked("Name?");
}

#[tokio::test]
async fn quiet_applies_to_listings_help_and_json_but_parse_errors_remain_visible() {
    for command in [
        "-q list",
        "list --quiet",
        "help inspect:output --quiet",
        "--quiet --help",
        "--help --quiet",
        "inspect:output -q --help",
        "inspect:output --help -q",
        "route:list --json -q",
    ] {
        let result = app().command(command).await;
        result.assert_successful();
        assert_eq!(result.output(), "", "{command}");
        assert_eq!(result.error_output(), "", "{command}");
    }
    for command in [
        "inspect:output -q --unknown",
        "inspect:output -q -v",
        "-q inspect:output -v",
        "-v inspect:output -q",
    ] {
        let result = app().command(command).await;
        result.assert_exit_code(2);
        assert_eq!(result.output(), "");
        assert!(!result.error_output().is_empty());
    }
}

#[tokio::test]
async fn global_flags_alone_preserve_the_default_serve_command() {
    for command in ["-q", "-vv", "--quiet -n", "-nv"] {
        app()
            .command(command)
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("requires the application's binary");
    }
    for command in ["-v --port=invalid", "--quiet --port=invalid"] {
        app().command(command).await.assert_exit_code(2);
    }
}

#[tokio::test]
async fn nested_clap_subcommands_inherit_flags_and_add_verbose_counts() {
    #[derive(clap::Subcommand)]
    enum Task {
        Check,
    }
    #[derive(clap::Parser)]
    #[command(name = "nested")]
    struct Nested {
        #[command(subcommand)]
        task: Task,
    }
    #[laravel::console::command]
    impl Nested {
        async fn handle(self, console: &mut Console) {
            let Task::Check = self.task;
            assert_eq!(console.verbosity(), Verbosity::VeryVerbose);
        }
    }
    let application = Application::configure()
        .replace_env(Env::default())
        .with_commands(|commands, _| {
            commands.add::<Nested>();
        })
        .create();
    for command in ["-v nested check -v", "nested -v check --verbose", "nested check -vv"] {
        application.command(command).await.assert_successful();
    }
    let help = application.command("nested check --help").await;
    help.assert_successful();
    assert!(help.output().contains("Usage: app nested check"));
    assert!(!help.output().contains("Commands:"));
    let short = application.command("nested check -h").await;
    short.assert_successful();
    assert_eq!(help.output(), short.output());
    application.command("nested -q check -v").await.assert_exit_code(2);
}

#[test]
fn command_definitions_cannot_shadow_global_options() {
    #[derive(clap::Parser)]
    #[command(name = "shadow-id")]
    struct ShadowId {
        quiet: String,
    }
    #[laravel::console::command]
    impl ShadowId {
        async fn handle(self) {
            let _ = self.quiet;
        }
    }
    #[derive(clap::Parser)]
    #[command(name = "shadow-flag")]
    struct ShadowFlag {
        #[arg(short = 'v', long)]
        detail: bool,
    }
    #[laravel::console::command]
    impl ShadowFlag {
        async fn handle(self) {
            let _ = self.detail;
        }
    }
    #[derive(clap::Parser)]
    #[command(name = "shadow-alias")]
    struct ShadowAlias {
        #[arg(long, alias = "quiet")]
        hide: bool,
    }
    #[laravel::console::command]
    impl ShadowAlias {
        async fn handle(self) {
            let _ = self.hide;
        }
    }
    #[derive(clap::Parser)]
    #[command(name = "shadow-interaction")]
    struct ShadowInteraction {
        #[arg(short = 'n', long)]
        dry_run: bool,
    }
    #[laravel::console::command]
    impl ShadowInteraction {
        async fn handle(self) {
            let _ = self.dry_run;
        }
    }
    for register in [
        |commands: &mut laravel::console::Commands| {
            commands.add::<ShadowId>();
        },
        |commands: &mut laravel::console::Commands| {
            commands.add::<ShadowFlag>();
        },
        |commands: &mut laravel::console::Commands| {
            commands.add::<ShadowAlias>();
        },
        |commands: &mut laravel::console::Commands| {
            commands.add::<ShadowInteraction>();
        },
    ] {
        let error = Application::configure()
            .replace_env(Env::default())
            .with_commands(move |commands, _| register(commands))
            .try_create()
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("reserved quiet, verbose, or no-interaction options"),
            "{error}"
        );
    }
}
