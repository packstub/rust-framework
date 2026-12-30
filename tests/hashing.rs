use laravel::Application;
use laravel::config::Env;
use laravel::config::hashing::Hashing;
use laravel::hash::{self, PasswordTooLong};
use laravel::http::StatusCode;

fn app(rounds: &str) -> Application {
    Application::configure()
        .replace_env(Env::from_iter([("BCRYPT_ROUNDS", rounds)]))
        .create()
}

#[tokio::test]
async fn passwords_hash_as_2y_with_the_configured_rounds_and_check() {
    app("5")
        .scope(async || {
            let hash = hash::make("secret-password").await?;

            assert!(hash.as_str().starts_with("$2y$05$"), "{}", hash.as_str());
            assert_eq!(hash.as_str().len(), 60);
            assert!(hash::check("secret-password", &hash).await);
            assert!(!hash::check("secret-passwore", &hash).await);
            assert_ne!(hash::make("secret-password").await?, hash, "each hash has its own salt");
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn hashes_need_rehashing_unless_they_are_2y_with_the_configured_rounds() {
    let hash = app("4")
        .scope(async || hash::make("secret-password").await)
        .await
        .unwrap();
    let as_2b = hash.as_str().replacen("$2y$", "$2b$", 1);

    app("4")
        .scope(async || {
            assert!(!hash::needs_rehash(&hash));
            assert!(hash::needs_rehash(&as_2b));
            assert!(hash::needs_rehash(""));
            assert!(hash::needs_rehash("secret-password"));
        })
        .await;
    app("5").scope(async || assert!(hash::needs_rehash(&hash))).await;
}

#[tokio::test]
async fn passwords_over_72_bytes_are_refused_rather_than_cut_short() {
    app("4")
        .scope(async || {
            let at_limit = "é".repeat(36);
            let hash = hash::make(&at_limit).await.unwrap();
            assert!(hash::check(&at_limit, &hash).await);

            let error = hash::make(&format!("{at_limit}a")).await.unwrap_err();
            assert!(error.is::<PasswordTooLong>());
            assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
        })
        .await;
}

#[test]
fn rounds_default_to_12_and_must_be_ones_bcrypt_accepts() {
    assert_eq!(Hashing::default().rounds, 12);
    assert_eq!(Hashing::from_env(&Env::default()).rounds, 12);

    for invalid in ["3", "32", "twelve"] {
        let env = Env::from_iter([("BCRYPT_ROUNDS", invalid)]);

        assert_eq!(Hashing::from_env(&env).rounds, 12);
        assert!(env.validate().unwrap_err().to_string().contains("BCRYPT_ROUNDS"));
    }
}

#[test]
fn rounds_set_out_of_range_in_code_stop_the_application_from_starting() {
    let error = Application::configure()
        .replace_env(Env::default())
        .with_config(|config, _| config.hashing.rounds = 40)
        .try_create()
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "the application's password hashing is invalid: bcrypt's rounds must be between 4 and 31, not 40"
    );
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn stored_hashes_bind_and_decode_as_text() -> laravel::Result<()> {
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::{self, DatabaseManager};
    use laravel::hash::PasswordHash;

    #[derive(db::FromRow)]
    struct User {
        password: PasswordHash,
        previous_password: Option<PasswordHash>,
    }

    let mut config = ConnectionConfig::new("sqlite::memory:");
    config.max_connections = 1;
    let connection = DatabaseManager::new(&Database::default(), "/tmp").connect(config)?;
    let password = PasswordHash::from("$2y$04$a00sXhTyLarJluVqJv6oIe39zZcRUDrmRAo3aeIuOn4SVlee0IjP2");
    let previous_password: Option<PasswordHash> = None;

    db::query!(
        connection,
        "CREATE TABLE users (password TEXT NOT NULL, previous_password TEXT)"
    )
    .statement()
    .await?;
    db::query!(connection, "INSERT INTO users VALUES ({password}, {previous_password})")
        .insert()
        .await?;
    let user = db::query!(connection, "SELECT * FROM users")
        .select_one_as::<User>()
        .await?
        .unwrap();
    let scalar: PasswordHash = db::query!(connection, "SELECT password FROM users")
        .scalar()
        .await?
        .unwrap();
    db::query!(connection, "INSERT INTO users (password) VALUES ({scalar})")
        .insert()
        .await?;
    let count: i64 = db::query!(connection, "SELECT COUNT(*) FROM users WHERE password = {scalar}")
        .scalar()
        .await?
        .unwrap();

    assert_eq!(user.password, password);
    assert_eq!(user.previous_password, None);
    assert_eq!(count, 2);
    Ok(())
}
