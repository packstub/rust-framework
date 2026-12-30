use std::cell::Cell;
use std::future::IntoFuture;
use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;
use laravel::Application;
use laravel::config::Env;
use laravel::console::{Choice, Console, clap};
use laravel::testing::MakesConsoleRequests;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Environment {
    Production,
    Staging,
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Feature {
    Mail,
    Queues,
    Missing,
}

#[derive(clap::Parser)]
#[command(name = "typed-setup")]
struct Setup {
    #[arg(default_value = "normal")]
    case: String,
}

#[laravel::console::command]
impl Setup {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let name = console.ask("Name?").default("Taylor").await?;
        let mut prompt = console
            .choice(
                "Environment?",
                [
                    Choice::new(Environment::Production, "Production").hint("Live traffic"),
                    Choice::new(
                        if self.case == "duplicate-menu" {
                            Environment::Production
                        } else {
                            Environment::Staging
                        },
                        "Staging",
                    )
                    .hint("Test traffic"),
                ],
            )
            .searchable()
            .validate(|value: &Environment| {
                assert!(!laravel::config().app.name.is_empty());
                if *value == Environment::Production {
                    Err("Use staging for this operation.")
                } else {
                    Ok(())
                }
            });
        if self.case != "no-default" {
            prompt = prompt.default(match self.case.as_str() {
                "missing-default" => Environment::Missing,
                "rejected-default" => Environment::Production,
                _ => Environment::Staging,
            });
        }
        let environment = prompt.await?;
        let reject = self.case == "rejected-multiple";
        let features = console
            .multiselect(
                "Features?",
                [
                    Choice::new(Feature::Mail, "Feature").hint("Email"),
                    Choice::new(Feature::Queues, "Feature").hint("Background work"),
                ],
            )
            .searchable()
            .required(true)
            .default(match self.case.as_str() {
                "missing-multiple" => vec![Feature::Missing],
                "duplicate-multiple" => vec![Feature::Mail, Feature::Mail],
                "empty-multiple" => vec![],
                _ => vec![Feature::Queues, Feature::Mail],
            })
            .validate(move |values: &[Feature]| {
                assert_eq!(values.first(), Some(&Feature::Mail));
                if reject { Err("Features rejected.") } else { Ok(()) }
            })
            .await?;
        let id = console
            .choice("Record?", [Choice::new(10u64, "Taylor"), Choice::new(20u64, "Jess")])
            .default(20u64)
            .await?;
        console.line(format!("{name}: {environment:?}, {features:?}, {id}"));
        console.success("Configured.");
        Ok(())
    }
}

#[derive(Clone)]
struct Record {
    id: u64,
    revision: Cell<u64>,
}

impl PartialEq for Record {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for Record {}

#[derive(clap::Parser)]
#[command(name = "typed-values")]
struct Values;

#[laravel::console::command]
impl Values {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let owned: String = console
            .choice("Owned?", [Choice::new("one".to_owned(), "One")])
            .default("one")
            .await?;
        let borrowed: &'static str = console
            .choice("Borrowed?", [Choice::new("one", "One")])
            .default("one")
            .await?;
        let simple: String = console.choice("Simple?", ["one"]).default("one").await?;
        let owned_many: Vec<String> = console.multiselect("Owned many?", ["one"]).default(["one"]).await?;
        let borrowed_many: Vec<&'static str> = console
            .multiselect("Borrowed many?", [Choice::new("one", "One")])
            .default(["one"])
            .await?;
        assert_eq!(owned, borrowed);
        assert_eq!(simple, borrowed);
        assert_eq!(owned_many, borrowed_many);
        let record = Record {
            id: 10,
            revision: Cell::new(1),
        };
        let chosen = console
            .choice("Object?", [Choice::new(record.clone(), "Taylor")])
            .default(Record {
                id: record.id,
                revision: Cell::new(999),
            })
            .validate(|record: &Record| {
                assert_eq!(record.revision.get(), 1);
                if record.id == 10 { Ok(()) } else { Err("Wrong record") }
            })
            .await?;
        console.line(format!("{}:{}", chosen.id, chosen.revision.get()));
        Ok(())
    }
}

fn app() -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_commands(|commands, _| {
            commands.add::<Setup>().add::<Values>();
        })
        .create()
}

#[tokio::test]
async fn heterogeneous_scripted_answers_keep_values_typed_and_selections_in_menu_order() {
    let result = app()
        .command("typed-setup")
        .expects_question("Name?", "Jess")
        .expects_choice("Environment?", Environment::Staging)
        .expects_multiselect("Features?", [Feature::Queues, Feature::Mail])
        .expects_choice("Record?", 20u64)
        .await;
    result
        .assert_successful()
        .assert_output_contains("Jess: Staging, [Mail, Queues], 20")
        .assert_error_output_contains("Configured.");
    assert_eq!(result.questions(), ["Name?", "Environment?", "Features?", "Record?"]);
    assert!(!result.error_output().contains('\x1b'));
}

#[tokio::test]
async fn typed_defaults_and_scripted_answers_have_the_same_behavior() {
    let application = app();
    let defaults = application.command("typed-setup -n").await;
    let scripted = application
        .command("typed-setup")
        .expects_question("Name?", "Taylor")
        .expects_choice("Environment?", Environment::Staging)
        .expects_multiselect("Features?", [Feature::Mail, Feature::Queues])
        .expects_choice("Record?", 20u64)
        .await;
    defaults.assert_successful();
    scripted.assert_successful();
    assert_eq!(defaults.output(), scripted.output());
    assert_eq!(defaults.error_output(), scripted.error_output());
}

#[tokio::test]
async fn typed_defaults_are_validated_and_missing_defaults_fail_without_waiting() {
    for (case, message) in [
        ("duplicate-menu", "unique option values"),
        ("missing-default", "isn't an option"),
        ("rejected-default", "Use staging"),
        ("no-default", "supply a default"),
        ("missing-multiple", "isn't an option"),
        ("duplicate-multiple", "selected more than once"),
        ("empty-multiple", "input required"),
        ("rejected-multiple", "Features rejected"),
    ] {
        app()
            .command(&format!("typed-setup {case} -n"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains(message);
    }
}

async fn failure(command: laravel::testing::TestCommand) -> String {
    let panic = AssertUnwindSafe(command.into_future())
        .catch_unwind()
        .await
        .unwrap_err();
    if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        panic.downcast_ref::<&str>().unwrap().to_string()
    }
}

#[tokio::test]
async fn incorrect_typed_answers_fail_automatically_with_useful_diagnostics() {
    let wrong_enum = failure(
        app()
            .command("typed-setup")
            .expects_question("Name?", "Taylor")
            .expects_choice("Environment?", Feature::Mail),
    )
    .await;
    assert!(wrong_enum.contains("Environment?"));
    assert!(wrong_enum.contains(
        "expected value type `core::console_choices::Environment`, received `core::console_choices::Feature`"
    ));
    for (answer, message) in [
        (Environment::Missing, "isn't an option"),
        (Environment::Production, "Use staging"),
    ] {
        assert!(
            failure(
                app()
                    .command("typed-setup")
                    .expects_question("Name?", "Taylor")
                    .expects_choice("Environment?", answer)
            )
            .await
            .contains(message)
        );
    }
    for (answers, message) in [
        (vec![Feature::Missing], "isn't an option"),
        (vec![Feature::Mail, Feature::Mail], "selected more than once"),
        (vec![], "input required"),
    ] {
        assert!(
            failure(
                app()
                    .command("typed-setup")
                    .expects_question("Name?", "Taylor")
                    .expects_choice("Environment?", Environment::Staging)
                    .expects_multiselect("Features?", answers)
            )
            .await
            .contains(message)
        );
    }
    let empty_wrong_type = failure(
        app()
            .command("typed-setup")
            .expects_question("Name?", "Taylor")
            .expects_choice("Environment?", Environment::Staging)
            .expects_multiselect("Features?", Vec::<Environment>::new()),
    )
    .await;
    assert!(empty_wrong_type.contains("expected value type `alloc::vec::Vec<core::console_choices::Feature>`, received `alloc::vec::Vec<core::console_choices::Environment>`"));
    let wrong_number = failure(
        app()
            .command("typed-setup")
            .expects_question("Name?", "Taylor")
            .expects_choice("Environment?", Environment::Staging)
            .expects_multiselect("Features?", [Feature::Mail])
            .expects_choice("Record?", 20u32),
    )
    .await;
    assert!(wrong_number.contains("expected value type `u64`, received `u32`"));
}

#[tokio::test]
async fn unmet_expectations_explain_why_the_command_missed_them() {
    let invalid_default = failure(
        app()
            .command("typed-setup missing-default")
            .expects_question("Name?", "Taylor")
            .expects_choice("Environment?", Environment::Staging),
    )
    .await;
    assert!(
        invalid_default.contains("invalid choice for `Environment?`: value of type"),
        "{invalid_default}"
    );
    let invalid_argument = failure(
        app()
            .command("typed-setup --unknown")
            .expects_question("Name?", "Taylor"),
    )
    .await;
    assert!(invalid_argument.contains("didn't ask"), "{invalid_argument}");
    assert!(
        invalid_argument.contains("exit code: 2") && invalid_argument.contains("unexpected argument `--unknown`"),
        "{invalid_argument}"
    );
}

#[tokio::test]
async fn string_expectations_work_with_owned_and_borrowed_string_menus_and_values_need_no_debug_or_sync() {
    let result = app()
        .command("typed-values")
        .expects_choice("Owned?", "one")
        .expects_choice("Borrowed?", "one".to_owned())
        .expects_choice("Simple?", "one")
        .expects_multiselect("Owned many?", ["one"])
        .expects_multiselect("Borrowed many?", ["one".to_owned()])
        .expects_choice(
            "Object?",
            Record {
                id: 10,
                revision: Cell::new(999),
            },
        )
        .await;
    result.assert_successful().assert_output_contains("10:1");
    app().command("typed-values -n").await.assert_successful();
}

#[tokio::test]
async fn concurrent_invocations_and_unused_typed_expectations_remain_isolated() {
    let application = app();
    let (first, second) = tokio::join!(
        application
            .command("typed-setup")
            .expects_question("Name?", "First")
            .expects_choice("Environment?", Environment::Staging)
            .expects_multiselect("Features?", [Feature::Mail])
            .expects_choice("Record?", 10u64),
        application
            .command("typed-setup")
            .expects_question("Name?", "Second")
            .expects_choice("Environment?", Environment::Staging)
            .expects_multiselect("Features?", [Feature::Mail, Feature::Queues])
            .expects_choice("Record?", 20u64),
    );
    first
        .assert_successful()
        .assert_output_contains("First: Staging, [Mail], 10");
    second
        .assert_successful()
        .assert_output_contains("Second: Staging, [Mail, Queues], 20");
    assert!(
        failure(
            application
                .command("list")
                .expects_choice("Environment?", Environment::Staging)
        )
        .await
        .contains("didn't ask")
    );
}

#[derive(clap::Parser)]
#[command(name = "caught-selection")]
struct CaughtSelection {
    #[arg(long)]
    multiple: bool,
}

#[laravel::console::command]
impl CaughtSelection {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        if self.multiple {
            let _ = console
                .multiselect("Features?", [Choice::new(Feature::Mail, "Mail")])
                .default(Vec::<Feature>::new())
                .await;
        } else {
            let _ = console
                .choice(
                    "Environment?",
                    [
                        Choice::new(Environment::Production, "Production"),
                        Choice::new(Environment::Staging, "Staging"),
                    ],
                )
                .validate(|value: &Environment| {
                    if *value == Environment::Production {
                        Err("Use staging")
                    } else {
                        Ok(())
                    }
                })
                .await;
        }
        console.line("Continued.");
        Ok(())
    }
}

#[tokio::test]
async fn caught_typed_errors_fail_expectations_and_optional_empty_answers_keep_their_type() {
    let application = Application::configure()
        .replace_env(Env::default())
        .with_commands(|commands, _| {
            commands.add::<CaughtSelection>();
        })
        .create();
    application
        .command("caught-selection --multiple")
        .expects_multiselect("Features?", Vec::<Feature>::new())
        .await
        .assert_successful();
    for (command, message) in [
        (
            application
                .command("caught-selection")
                .expects_choice("Environment?", Feature::Mail),
            "expected value type",
        ),
        (
            application
                .command("caught-selection")
                .expects_choice("Environment?", Environment::Missing),
            "isn't an option",
        ),
        (
            application
                .command("caught-selection")
                .expects_choice("Environment?", Environment::Production),
            "Use staging",
        ),
        (
            application
                .command("caught-selection --multiple")
                .expects_multiselect("Features?", Vec::<Environment>::new()),
            "expected value type",
        ),
        (
            application
                .command("caught-selection --multiple")
                .expects_multiselect("Features?", [Feature::Mail, Feature::Mail]),
            "selected more than once",
        ),
    ] {
        assert!(failure(command).await.contains(message));
    }
    assert!(
        failure(
            application
                .command("caught-selection --multiple -n")
                .expects_multiselect("Features?", Vec::<Feature>::new())
        )
        .await
        .contains("didn't ask")
    );
}

#[tokio::test]
async fn required_choice_rejects_blank_values_for_any_as_ref_str_type() {
    use std::borrow::Cow;

    #[derive(clap::Parser)]
    #[command(name = "cow-choice")]
    struct CowChoice {
        #[arg(long)]
        optional: bool,
    }

    #[laravel::console::command]
    impl CowChoice {
        async fn handle(self, console: &mut Console) -> laravel::Result<()> {
            let value = console
                .choice(
                    "Tag?",
                    [
                        Choice::new(Cow::Borrowed("   "), "Blank"),
                        Choice::new(Cow::Borrowed("rust"), "Rust"),
                    ],
                )
                .default(Cow::Borrowed("   "))
                .required(true)
                .required(!self.optional)
                .await?;
            console.line(value);
            Ok(())
        }
    }

    let application = Application::configure()
        .replace_env(Env::default())
        .with_commands(|commands, _| {
            commands.add::<CowChoice>();
        })
        .create();

    application
        .command("cow-choice -n")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("input required");
    application
        .command("cow-choice")
        .expects_choice("Tag?", Cow::Borrowed("rust"))
        .await
        .assert_successful()
        .assert_output_contains("rust");
    application
        .command("cow-choice --optional -n")
        .await
        .assert_successful();
}

#[derive(clap::Parser)]
#[command(name = "find-user")]
struct FindUser {
    #[arg(long)]
    fallback: bool,
}

#[laravel::console::command]
impl FindUser {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let search = console
            .search("User?", |query: String| async move {
                assert!(!laravel::config().app.name.is_empty());
                if query == "fail" {
                    return Err(laravel::Error::msg("the users table is missing"));
                }
                Ok([(1u64, "Taylor"), (2, "Jess"), (3, "James")]
                    .into_iter()
                    .filter(move |(_, name)| name.to_lowercase().starts_with(&query))
                    .map(|(id, name)| Choice::new(id, name)))
            })
            .validate(|&id| {
                assert!(!laravel::config().app.name.is_empty());
                if id == 2 {
                    Err("That user is protected.")
                } else {
                    Ok(())
                }
            })
            .await;

        let id = match search {
            Ok(id) => id,
            Err(laravel::console::PromptError::Search { .. }) if self.fallback => {
                console.ask("User ID?").await?.parse()?
            }
            Err(error) => return Err(error.into()),
        };
        console.line(format!("Picked {id}."));
        Ok(())
    }
}

#[tokio::test]
async fn search_prompts_pick_a_typed_value_from_the_results_of_the_scripted_query() {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_commands(|commands, _| {
            commands.add::<FindUser>();
        })
        .create();

    app.command("find-user")
        .expects_search("User?", "j", 3u64)
        .await
        .assert_successful()
        .assert_output_contains("Picked 3.");

    let outside_results = failure(app.command("find-user").expects_search("User?", "j", 1u64)).await;
    assert!(
        outside_results.contains(r#"u64 isn't an option in the results for "j""#),
        "{outside_results}"
    );

    let wrong_type = failure(app.command("find-user").expects_search("User?", "j", "James")).await;
    assert!(
        wrong_type.contains("expected value type `u64`, received `&str`"),
        "{wrong_type}"
    );
    assert!(!wrong_type.contains("in the results for"), "{wrong_type}");

    let rejected = failure(app.command("find-user").expects_search("User?", "j", 2u64)).await;
    assert!(rejected.contains("That user is protected."), "{rejected}");

    app.command("find-user")
        .expects_search("User?", "fail", 1u64)
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("couldn't search the options for `User?`: the users table is missing");

    app.command("find-user --fallback")
        .expects_search("User?", "fail", 1u64)
        .expects_question("User ID?", "42")
        .await
        .assert_successful()
        .assert_output_contains("Picked 42.");

    app.command("find-user -n")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("supply a default");
}
