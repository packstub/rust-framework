# Laravel Rust Changelog

## [Unreleased](https://github.com/laravel/rust-framework/compare/v0.7.0...0.x)

## [v0.7.0](https://github.com/laravel/rust-framework/compare/v0.6.0...v0.7.0) - 2026-12-26

Before you upgrade, read the [upgrade guide](docs/upgrade.md#v0-7-0). If your environment sets `ASSET_URL`, your pages now load their assets from it.

### Added

* Set `ASSET_URL` to [serve your built Vite assets from a CDN](docs/templates.md#serving-assets-from-a-cdn). [#1587](https://github.com/laravel/rust-framework/pull/1587)
* Set `SQS_REGION` when your [SQS queues](docs/queues.md#amazon-sqs) are in a different region from your other AWS services. [#1582](https://github.com/laravel/rust-framework/pull/1582)
* The HTTP client uses HTTP/2 when the server supports it. [#1590](https://github.com/laravel/rust-framework/pull/1590)
* `json_contains` can use a GIN index on PostgreSQL and a multi-valued index on MySQL. [#1579](https://github.com/laravel/rust-framework/pull/1579)
* AI tools can return images and files to the model on every provider, instead of only text. [#1576](https://github.com/laravel/rust-framework/pull/1576)
* Agents can send PDFs, audio, and other files to OpenAI-compatible providers, instead of only images. [#1593](https://github.com/laravel/rust-framework/pull/1593)

### Changed

* Stored AI conversations keep a [reference to each file](docs/ai.md#conversations) attached from a storage disk or a local path, instead of a copy of the file. [#1574](https://github.com/laravel/rust-framework/pull/1574)
* Gemini requests fail when a web search has a domain filter, because Gemini can't apply it. [#1592](https://github.com/laravel/rust-framework/pull/1592)
* Typesense searches that filter by `null` return an error, and so do Meilisearch searches that compare a range or a list with `null`. [#1605](https://github.com/laravel/rust-framework/pull/1605)
* [`workflow:recover`](docs/workflows.md#commands) waits until a run is 15 minutes overdue, so it no longer repeats jobs that are still in the queue. [#1594](https://github.com/laravel/rust-framework/pull/1594)
* `.env` is loaded into the process environment before your application is built, so libraries you set up in a service provider can read it. [#1603](https://github.com/laravel/rust-framework/pull/1603)

### Fixed

Database, cache, and queues:

* Changing join rows through a filtered `belongs_to_many` relationship leaves the pair's other join rows alone. [#1578](https://github.com/laravel/rust-framework/pull/1578)
* On MySQL and MariaDB, an update that both sets a column and reads it in another expression reads the value from before the update. [#1606](https://github.com/laravel/rust-framework/pull/1606)
* SQLite compares decimals as numbers in raw expressions and subquery results. [#1588](https://github.com/laravel/rust-framework/pull/1588)
* The database cache store accepts keys longer than 255 characters. [#1573](https://github.com/laravel/rust-framework/pull/1573)
* Large SQS payloads are kept for 14 days after a delayed job is due, instead of 14 days after you dispatch it. [#1600](https://github.com/laravel/rust-framework/pull/1600)
* API requests that use a session follow `PreventStaleDatabaseReads` when your `web` middleware group has it. [#1602](https://github.com/laravel/rust-framework/pull/1602)

AI SDK:

* Web searches on OpenAI and xAI follow the domains you allow or block. [#1592](https://github.com/laravel/rust-framework/pull/1592)
* Failover tries the next provider when it can't connect to the first one. [#1565](https://github.com/laravel/rust-framework/pull/1565)
* A stream from Anthropic or an OpenAI-compatible provider that ends early fails instead of looking like a complete answer. [#1584](https://github.com/laravel/rust-framework/pull/1584)
* Errors that an OpenAI-compatible provider sends in a successful response or in a stream are reported as errors. [#1598](https://github.com/laravel/rust-framework/pull/1598)
* When OpenAI refuses a request, you receive the refusal message, and Laravel doesn't ask for the structured output again. [#1591](https://github.com/laravel/rust-framework/pull/1591)
* A failed attempt at structured output no longer stays in the stored conversation. [#1585](https://github.com/laravel/rust-framework/pull/1585)
* Tools and output with open-ended fields, such as a `serde_json::Value` or a map, work on OpenAI. [#1595](https://github.com/laravel/rust-framework/pull/1595)
* A `null` reply for a field with a Serde default uses the default. [#1597](https://github.com/laravel/rust-framework/pull/1597)
* An agent can't run a tool that you removed for the current step. [#1570](https://github.com/laravel/rust-framework/pull/1570)
* `output()` keeps the tools of an agent you build inline. [#1568](https://github.com/laravel/rust-framework/pull/1568)
* System messages in a conversation's history reach Anthropic, OpenAI, and Gemini. [#1566](https://github.com/laravel/rust-framework/pull/1566)
* Claude requests use the thinking and sampling settings that the model's version supports. [#1567](https://github.com/laravel/rust-framework/pull/1567), [#1596](https://github.com/laravel/rust-framework/pull/1596)
* Provider options under `xai` reach xAI. [#1604](https://github.com/laravel/rust-framework/pull/1604)
* Gemini conversations continue after Laravel repairs a tool call. [#1601](https://github.com/laravel/rust-framework/pull/1601)
* A conversation is no longer marked as waiting for approval after you answer its tool calls. [#1589](https://github.com/laravel/rust-framework/pull/1589)
* Pruning old conversations deletes them in batches. [#1571](https://github.com/laravel/rust-framework/pull/1571)
* Uploads and generated media get the right extension and MIME type, such as `.aac` and `.webm`. [#1569](https://github.com/laravel/rust-framework/pull/1569), [#1583](https://github.com/laravel/rust-framework/pull/1583)
* Traces for streamed agents appear under the request that started them. [#1572](https://github.com/laravel/rust-framework/pull/1572)

Other fixes:

* A process keeps all of its output when your output callback is slow. [#1599](https://github.com/laravel/rust-framework/pull/1599)
* Placeholders in translated template text show nothing for `None`, instead of the word `none`. [#1586](https://github.com/laravel/rust-framework/pull/1586)

## [v0.6.0](https://github.com/laravel/rust-framework/compare/v0.5.0...v0.6.0) - 2026-12-26

Before you upgrade, read the [upgrade guide](docs/upgrade.md#v0-6-0). Some default table names have changed, and login attempts are now throttled by default.

### API authentication

Your users can now [create personal access tokens](docs/api-authentication.md) for mobile apps, scripts, and integrations. You may limit each token to scopes such as `orders:read`, give it an expiration date, and revoke it at any time. Your own frontend may instead [call API routes with its session cookie](docs/api-authentication.md#single-page-apps) and CSRF protection. Both work with your existing user provider and `Authenticate` middleware, and you enable each one separately. [#1435](https://github.com/laravel/rust-framework/pull/1435), [#1495](https://github.com/laravel/rust-framework/pull/1495)

### Two-factor authentication

Users can now [protect their accounts with an authenticator app](docs/two-factor-authentication.md). Laravel generates the QR code and recovery codes, and your existing login handler sends users who have enabled it to your challenge page. [#1472](https://github.com/laravel/rust-framework/pull/1472)

The same release adds more ways to protect accounts:

* [`RequirePassword`](docs/authentication.md#password-confirmation) asks users to confirm their password before they reach a sensitive page.
* `attempt` and `validate` allow [five attempts per minute](docs/authentication.md#throttling-login-attempts) by default.
* [`logout_other_devices`](docs/authentication.md#logging-out-other-devices) signs a user out everywhere else.

### Database queries

* Sort and filter models by a relationship's [sum, average, minimum, or maximum](docs/model-relationships.md#other-aggregate-functions), such as `User::posts.sum(Post::votes).desc()`. [#1416](https://github.com/laravel/rust-framework/pull/1416)
* Update a table with values from another table or query using [`update_from`](docs/queries.md#updating-from-another-source). [#1468](https://github.com/laravel/rust-framework/pull/1468)
* Lock only some of the joined tables with [`lock_only`](docs/queries.md#locking-specific-tables), or let other transactions insert related rows with [`lock_for_no_key_update`](docs/queries.md#non-key-updates). [#1468](https://github.com/laravel/rust-framework/pull/1468)
* Use column types Laravel doesn't know, such as PostgreSQL's `ltree`, by [defining a Rust type](docs/database.md#custom-database-types) and creating the column with `raw_column`. `db::raw!` also accepts [columns and other expressions](docs/queries.md#capturing-expressions). [#1420](https://github.com/laravel/rust-framework/pull/1420)
* Store IP addresses in PostgreSQL's native `inet` type with [`ip_address`](docs/database.md#ip-addresses). [#1421](https://github.com/laravel/rust-framework/pull/1421)
* Open SQLite files through another VFS with the `vfs` URL parameter. [#1385](https://github.com/laravel/rust-framework/pull/1385)

### File storage

* Delete many files with one call to [`delete_many`](docs/filesystem.md#deleting-files). [#1415](https://github.com/laravel/rust-framework/pull/1415)
* Choose the [encryption and storage class](docs/filesystem.md#s3-encryption-and-storage-class) of an S3 disk's files, and use the disk's [AWS SDK client](docs/filesystem.md#s3-client) for requests Laravel has no method for. [#1453](https://github.com/laravel/rust-framework/pull/1453)

### Queues, mail, and commands

* Set how often Laravel retries [queued mail](docs/mail.md#queueing-mail) with `MAIL_TRIES` and `MAIL_BACKOFF`, or with `tries` and `backoff` on one email. [#1467](https://github.com/laravel/rust-framework/pull/1467)
* Retry a failed job from your own code with [`queue::retry`](docs/queues.md#retrying-from-application-code). [#1451](https://github.com/laravel/rust-framework/pull/1451)
* Return `laravel::queue::Refused` from a custom mail transport or notification channel to stop retrying a message that can't be delivered. [#1410](https://github.com/laravel/rust-framework/pull/1410)
* Set how long a command's [isolation lock](docs/console.md#isolatable-commands) lasts with `#[command("feeds:sync", isolated, isolated_for = 10.minutes())]`. [#1413](https://github.com/laravel/rust-framework/pull/1413)
* Skip `task::sleep` pauses in tests with [`task::fake_sleep`](docs/tasks.md#testing-pauses). [#1454](https://github.com/laravel/rust-framework/pull/1454)

### AI SDK

* Record failed streams with [`on_error`](docs/ai.md#http-streams). [#1409](https://github.com/laravel/rust-framework/pull/1409)
* Report your AG-UI client's own IDs with `thread_id` and `run_id`. [#1414](https://github.com/laravel/rust-framework/pull/1414)
* Read the provider's own usage details, such as Anthropic's web search count, from each step's `raw_usage`. [#1509](https://github.com/laravel/rust-framework/pull/1509)
* Turn on Anthropic beta features with [`header`](docs/ai.md#anthropic-beta-headers). [#1511](https://github.com/laravel/rust-framework/pull/1511)
* Check whether a provider supports images, audio, or another kind of AI with `Ai::supports`. [#1390](https://github.com/laravel/rust-framework/pull/1390)

### Laravel Cloud error monitoring

When you turn on error monitoring for an environment on [Laravel Cloud](https://laravel.com/cloud), Laravel now [sends server errors and panics](docs/errors.md#reporting-errors) to the environment's Issues page with their stack traces, even when `APP_DEBUG=false`. Reports from requests also include the URL, route, and headers, with sensitive headers such as `Authorization` and `Cookie` redacted. Reports from commands include the command line, with options such as `--password` and `--token` redacted. [#1369](https://github.com/laravel/rust-framework/pull/1369), [#1372](https://github.com/laravel/rust-framework/pull/1372)

### Added

* `trust_forwarded_headers` chooses [which forwarded headers](docs/middleware.md#trusting-proxies) Laravel accepts from your proxies. [#1424](https://github.com/laravel/rust-framework/pull/1424)
* `distinct(email)` on a list checks that [no two items share a field's value](docs/validation.md#contains-and-distinct). [#1506](https://github.com/laravel/rust-framework/pull/1506)
* `one_of` and `not_one_of` accept a path to a constant list. [#1407](https://github.com/laravel/rust-framework/pull/1407)

### Changed

* Default table names, resource route parameters, and the `plural` and `singular` string helpers follow new English inflection rules. For example, the `Feedback` model now uses the `feedback` table.
* `Error::frames` now starts at the `?` that converted the error or the line that panicked, instead of the frames that recorded the trace. [#1369](https://github.com/laravel/rust-framework/pull/1369)
* Visitors who read Traditional Chinese, such as `zh_TW`, no longer see Simplified Chinese translations. [#1399](https://github.com/laravel/rust-framework/pull/1399)

### Fixed

Database:

* MySQL and MariaDB upserts fail with a unique violation, instead of updating a different row, when a row conflicts on another unique index. [#1428](https://github.com/laravel/rust-framework/pull/1428)
* `update!` writes the new values again after a rolled back transaction. [#1426](https://github.com/laravel/rust-framework/pull/1426)
* Updating a nested JSON path creates missing and null parents, and setting a path to a null expression on PostgreSQL no longer erases the column. [#1425](https://github.com/laravel/rust-framework/pull/1425), [#1423](https://github.com/laravel/rust-framework/pull/1423)
* Comparisons with a whole JSON column match arrays and objects on MySQL and MariaDB. [#1452](https://github.com/laravel/rust-framework/pull/1452), [#1473](https://github.com/laravel/rust-framework/pull/1473)
* Relationships that use `distinct` with a join no longer repeat models in limited eager loads and aggregates. [#1417](https://github.com/laravel/rust-framework/pull/1417)
* Waiting for a database cache lock continues when MySQL reports a deadlock. [#1455](https://github.com/laravel/rust-framework/pull/1455)
* Cursor pagination works with binary columns. [#1466](https://github.com/laravel/rust-framework/pull/1466)
* PostgreSQL `time_tz` columns can be read. [#1419](https://github.com/laravel/rust-framework/pull/1419)
* Selecting `*` works through a transaction-mode pooler when `statement_cache_capacity` is `0`. [#1394](https://github.com/laravel/rust-framework/pull/1394)
* SQLite schema dumps leave out shadow tables with newer versions of `sqlite3`. [#1387](https://github.com/laravel/rust-framework/pull/1387)
* Query listeners and errors report your application's line for model queries. [#1510](https://github.com/laravel/rust-framework/pull/1510)
* Tests that refresh a SQLite file no longer fail with "database is locked". [#1456](https://github.com/laravel/rust-framework/pull/1456)

AI SDK:

* Failover retries only the failed step, so an agent never runs its tools twice. [#1389](https://github.com/laravel/rust-framework/pull/1389)
* A stream that ends early fails instead of looking like a complete answer. [#1396](https://github.com/laravel/rust-framework/pull/1396)
* Tool calls cut off by the token limit no longer run. [#1512](https://github.com/laravel/rust-framework/pull/1512)
* Tool approval checks see the same arguments the tool runs with. [#1397](https://github.com/laravel/rust-framework/pull/1397)
* Conversations keep working after a stopped stream, a failed step, or a new message sent while a tool call waits for approval. [#1392](https://github.com/laravel/rust-framework/pull/1392), [#1393](https://github.com/laravel/rust-framework/pull/1393)
* Anthropic web searches stay in the conversation between steps. [#1513](https://github.com/laravel/rust-framework/pull/1513)
* Requests may run as long as their own timeout, instead of stopping after 30 seconds. [#1507](https://github.com/laravel/rust-framework/pull/1507)
* Errors no longer include API keys that a provider quotes. [#1411](https://github.com/laravel/rust-framework/pull/1411)
* OpenAI-compatible endpoints may send numeric content and tool calls without an index. [#1386](https://github.com/laravel/rust-framework/pull/1386), [#1408](https://github.com/laravel/rust-framework/pull/1408)
* The conversation tables migrate on MySQL. [#1406](https://github.com/laravel/rust-framework/pull/1406)
* Tracing spans for agents no longer include other tasks' work. [#1450](https://github.com/laravel/rust-framework/pull/1450)

Other fixes:

* Date comparison rules read each field in its own `date_format`. [#1514](https://github.com/laravel/rust-framework/pull/1514)
* The development reload script no longer holds connections open for pages in the back/forward cache. [#1391](https://github.com/laravel/rust-framework/pull/1391)
* Building without a database driver reports one error that names the driver features. [#1384](https://github.com/laravel/rust-framework/pull/1384)

## [v0.5.0](https://github.com/laravel/rust-framework/compare/v0.4.0...v0.5.0) - 2026-12-22

### AI SDK

Enable the `ai` feature to [build with AI models](docs/ai.md) from providers such as Laravel Cloud, Anthropic, OpenAI, and Gemini. You can define agents with tools and structured output, stream responses to the browser, generate images and audio, transcribe recordings, create embeddings, and classify content. [#909](https://github.com/laravel/rust-framework/pull/909)

Vector queries such as `similar_to` also accept plain text when the feature is enabled, and Laravel [generates the embedding](docs/ai.md#querying-embeddings) for you.

### Localization

Laravel can now [show your application in other languages](docs/localization.md). Write translations in JSON files such as `lang/es.json`, and retrieve them with `lang::get!` and `lang::choice!`. You can also translate validation messages and Laravel's other text, and send mail and notifications in each recipient's language. Set the default and fallback languages with `APP_LOCALE` and `APP_FALLBACK_LOCALE`. [#309](https://github.com/laravel/rust-framework/pull/309)

### Unique job dispatch results

Awaiting `queue::dispatch`, `queue::bulk`, or `queue::chain` now returns `Option<JobId>`, `Vec<Option<JobId>>`, and `Option<ChainDispatched>`, yielding `None` when a unique job is skipped because another dispatch already holds its lock. The [upgrade guide](docs/upgrade.md#v0-5-0) shows what to change.

### IPv6 rate limits

Laravel now [limits guest requests](docs/rate-limiting.md) by IPv6 `/64` network and login attempts by login and network. IPv4 limits still apply per address. Use `request.ip_network()` for the same behavior in custom limits.

### Lost database connections

Before reusing a database connection, Laravel now pings it if it has been idle for more than one second instead of one minute. Laravel sends no pings while the pool is idle.

Laravel now retries reads and writes once on a new connection if the database connection drops. Remove calls to `retry_on_lost_connection()`. Laravel skips the retry for cursors and queries inside transactions. If the database committed a write before the connection dropped, the retry can apply it twice.

### Changed

* `Auth::validate` now works on routes without a session, such as stateless `/api/*` login endpoints and routes authenticated by a `RequestGuard`, whenever the application registers a session guard for the user type.

### Fixed

* `update!` and `UpdateBuilder` now keep an explicit `updated_at` value even when it equals the value the model already holds, instead of replacing it with the current time.
* Scoped futures and panic-catching wrappers now keep large futures off the stack in debug builds, preventing stack overflows on 2 MiB worker and test threads when running scheduled tasks, nested `Context::scope` calls, or synchronous queue jobs.
* `#[derive(Section)]` fields combining `separator` with a string `default` now split the default on the separator instead of failing to compile.

## [v0.4.0](https://github.com/laravel/rust-framework/compare/v0.3.0...v0.4.0) - 2026-12-16

### Unique jobs

Use `#[job(unique)]` to [ignore duplicate dispatches](docs/queues.md#unique-jobs) while a job is waiting or running. Return a `unique_id` to keep one job per record, or use `#[job(unique_for = 1.hours())]` to limit how long the lock lasts. [#1124](https://github.com/laravel/rust-framework/pull/1124)

### Relationship queries

You can now [filter an eager load](docs/model-relationships.md#constraining-eager-loads) and decide whether to keep users who have no matching posts. [#1111](https://github.com/laravel/rust-framework/pull/1111)

| Method | Which users appear? | Which posts load? |
| --- | --- | --- |
| `with_where(User::posts, published)` | All users | Published posts only |
| `with_required(User::posts)` | Users with at least one post | All their posts |
| `with_required_where(User::posts, published)` | Users with at least one published post | Published posts only |

Pass the same condition to `with_count_where` to count matching posts without loading them. If you already have a user or a list of users, `load_where` loads only matching posts.

### Added

* [Transaction observers](docs/database.md#observing-a-transaction) (`db::observe_transaction` and `Transaction::observe`) let you check or await whether a transaction or savepoint committed, rolled back, or ended with an unknown outcome, even if an after-commit callback fails.
* [`context::on_finish` and `context::on_finish_for`](docs/context.md#finish-callbacks) let handlers and packages run async cleanup or flush buffered changes once a request, command, job, scheduled task, background task, or streamed response producer finishes. [#1183](https://github.com/laravel/rust-framework/pull/1183)
* [`chunk_by_id` and `lazy_by_id`](docs/queries.md#chunking-and-streaming) now support UUID, ULID, and string keys. If a page ends with a NULL key, the stream returns an error instead of silently skipping the remaining rows.
* [Conditional validation rules](docs/validation.md#conditional-rules) now match any value in an array, vector, or slice. You may pass enum variants directly, as in `required_if(status, [Status::Shipped, Status::Delivered])`. To keep comparing an entire array, use `required_if(ids, json!([1, 2]))`. [#1201](https://github.com/laravel/rust-framework/pull/1201)
* [`event::has_listeners::<OrderPlaced>()`](docs/events.md#dispatching-events) lets you skip work that only registered listeners need. [#1181](https://github.com/laravel/rust-framework/pull/1181)
* [Batch tests](docs/queues.md#testing-batches) can assert directly on batched jobs, including jobs inside chains within a batch, with `assert_batched_job`, `assert_batched_job_where`, `assert_batched_job_times`, and `batched_jobs`.
* [`View::with_value`](docs/views.md#passing-minijinja-values) passes a `minijinja::Value`, such as an object with methods, to a template without serializing it to JSON. [#1206](https://github.com/laravel/rust-framework/pull/1206)
* [Laravel Precognition](docs/validation.md#precognition) lets Inertia validate fields as users fill out a form. Call `precognitive()` on a route or group to check the rules on `Valid<T>` without running the handler. [#1127](https://github.com/laravel/rust-framework/pull/1127)
* [Optional filters](docs/queries.md#combining-conditions) skip missing values with `eq_if_some` and `contains_if_some`. `db::any_present` joins conditions with `or` and skips the group when none apply.
* [Isolatable commands](docs/console.md#isolatable-commands) let callers pass `--isolated` to skip a command when another instance holds the lock. Use `#[command("reports:generate", isolated)]` to take the lock on every run. [#1123](https://github.com/laravel/rust-framework/pull/1123)
* The [query builder](docs/queries.md#retrieving-rows) now returns a `404` for missing rows when you use `first_or_fail` or `find_or_fail`.
* [`request.bound()`](docs/routing.md#records-in-route-parameters) and [validation rules](docs/validation.md#authorizing-with-a-policy) can infer the route parameter from the model's name in snake case, such as `{blog_post}` for `BlogPost`. You may still name the parameter explicitly.
* [Form inputs](docs/validation.md#adding-rules-from-the-request) can combine `rules = Self::rules` with `anyone`, `authenticated`, or a policy.
* [S3 disks](docs/filesystem.md#s3-compatible-disks) now support `connect_timeout` to limit how long opening a connection takes and `timeout` to limit each request attempt. [#1121](https://github.com/laravel/rust-framework/pull/1121)
* [Mail tests](docs/mail.md#testing) can check recipients with `assert_sent_to` and `assert_queued_to`.
* [Authentication events](docs/authentication.md#events) let you listen for logins, lockouts, logouts, password resets, and email verification. You can also dispatch `Registered` from your sign-up handler. [#411](https://github.com/laravel/rust-framework/pull/411)
* [`auth.attempt(...).throttle(limit)`](docs/authentication.md#throttling-login-attempts) limits login attempts by email address or username and IP address. A successful login clears the count.
* [`attach_missing`](docs/model-relationships.md#attaching-and-syncing-join-rows) adds missing links to a many-to-many relationship and keeps existing links. If you pass join row values, Laravel writes them on both new and existing links. [#706](https://github.com/laravel/rust-framework/pull/706), [#1118](https://github.com/laravel/rust-framework/pull/1118)
* [Request guards](docs/authentication.md#fallback-guards) can try another guard with `or`, fall back to the session with `or_session`, or allow guests with `optional`. Handlers can extract `Option<Authenticated<User>>` to accept guests. [#548](https://github.com/laravel/rust-framework/pull/548), [#656](https://github.com/laravel/rust-framework/pull/656)
* `remember_for` sets how long remembered logins last. `logout_current_device` signs the user out on this device without invalidating remembered logins elsewhere. [#790](https://github.com/laravel/rust-framework/pull/790), [#383](https://github.com/laravel/rust-framework/pull/383)
* `create!`, `update!`, and fill structs accept `T` or `&T` for a `Json<T>` column. [#839](https://github.com/laravel/rust-framework/pull/839)
* Database connections can request a [fresh password](docs/database.md#short-lived-passwords) each time they open, including an Amazon RDS IAM token. `db::in_transaction()` reports whether the default connection has an open transaction. [#1090](https://github.com/laravel/rust-framework/pull/1090), [#994](https://github.com/laravel/rust-framework/pull/994)
* Migrations can use `timestamp_tz`, `timestamps_tz`, and `soft_deletes_tz` for time zone-aware timestamps on PostgreSQL. [#980](https://github.com/laravel/rust-framework/pull/980)
* `Response::error`, `errors::public_message`, and `Response::with_body` let middleware [format JSON errors](docs/errors.md#formatting-json-error-responses) without exposing internal details. Error reporters can opt into backtraces outside debug mode and read `Error::frames()`. [#1102](https://github.com/laravel/rust-framework/pull/1102), [#961](https://github.com/laravel/rust-framework/pull/961)
* `laravel event:list` shows listeners in execution order. `JobProcessed` now carries the error when a job fails, retries, or hits a rate limit. [#582](https://github.com/laravel/rust-framework/pull/582), [#408](https://github.com/laravel/rust-framework/pull/408)
* `assert_see_text`, `assert_dont_see_text`, and `assert_see_text_in_order` check response text while ignoring HTML tags and normalizing whitespace. [#717](https://github.com/laravel/rust-framework/pull/717)
* `Disk::path` returns the filesystem path of a file on a local disk. [#698](https://github.com/laravel/rust-framework/pull/698)
* [S3 disks](docs/filesystem.md#s3-compatible-disks) can share a bucket with separate path prefixes. Set `AWS_PREFIX` or call `S3Disk::prefix` to keep file paths relative to each disk. If you use an `S3Disk` struct literal, add `prefix: String::new()` to keep using the bucket root. [#1125](https://github.com/laravel/rust-framework/pull/1125)
* [Social login](docs/social-login.md#dynamic-client-credentials) can use a different OAuth client and callback URL for each login, such as a client stored in your database. Pass it to `social::provider(..).client(..)` before `redirect()` and `user()`. [#1205](https://github.com/laravel/rust-framework/pull/1205)
* `#[derive(laravel::Enum)]` exposes `VARIANTS` in declaration order. [#439](https://github.com/laravel/rust-framework/pull/439)
* Packages can [register additional service providers](docs/packages.md#registering-additional-providers) without asking applications to register each one. [#976](https://github.com/laravel/rust-framework/pull/976)
* [Reverb middleware](docs/websockets.md#middleware) runs in front of the `reverb:start` server. Register it with `with_reverb(|reverb, _| { reverb.middleware(...); })`. It takes the same `#[middleware]` functions as `with_middleware` and runs before the WebSocket upgrade and the HTTP API. [#1163](https://github.com/laravel/rust-framework/pull/1163)
* [`console.search`](docs/console.md#searching) runs a query each time the user types and returns the value of the result they pick, such as a user's ID. Commands no longer need to load every record into a `choice` menu. Tests answer it with `expects_search`.

### Changed

* [Transactions](docs/database.md#transactions) on writable SQLite connections now use `BEGIN IMMEDIATE` so competing writers wait before reading data they plan to update. [#1208](https://github.com/laravel/rust-framework/pull/1208)
* `one_of`, `not_one_of`, `contains`, and `doesnt_contain` now take an array in `#[validate]` attributes, including for a single value. You can pass [enum variants](docs/validation.md#enum-and-id-fields) directly. See the [upgrade guide](docs/upgrade.md#v0-4-0). [#1201](https://github.com/laravel/rust-framework/pull/1201)
* `laravel::str::Ulid` now displays and stores lowercase values. Check the [upgrade guide](docs/upgrade.md#v0-4-0) before querying existing uppercase keys on case-sensitive databases. The guide also covers models that already use the name `load_where`. [#988](https://github.com/laravel/rust-framework/pull/988), [#1111](https://github.com/laravel/rust-framework/pull/1111)
* `first_or_create` and `update_or_create` now require a lookup condition at compile time. [#1066](https://github.com/laravel/rust-framework/pull/1066)
* `queue:clear` asks for confirmation in production. Pass `--force` in unattended scripts. [#826](https://github.com/laravel/rust-framework/pull/826)
* `Decimal::round` rounds halfway values away from zero. [#386](https://github.com/laravel/rust-framework/pull/386)
* Multipart bodies not read as a Laravel form, such as with Axum's `Multipart`, are now held to `LimitBody` instead of `LimitUploads`.

### Fixed

* On PostgreSQL and SQLite, `cursor_paginate` now uses a row comparison when every ordered column sorts in the same direction, and bounds the first column when sort directions are mixed, so deep pages seek into a composite index instead of scanning every row before the cursor.
* `required_if`, `required_if_accepted`, `required_if_declined`, `prohibited_if_accepted`, and `prohibited_if_declined` now read an unchecked checkbox's `#[serde(default)]` value. For example, `required_if(same_as_shipping, false)` applies when a browser leaves the box out of the form. If Laravel can't decode a parent object, conditional rules ignore its nested fields.
* `load`, `load_missing`, `load_count` and the other aggregate loaders now query each model's own connection when a list holds models from several connections. Before, the whole list read from the first model's connection, so models that shared a key could receive another connection's records. Nested relations in `load_missing` follow the same rule. [#1191](https://github.com/laravel/rust-framework/pull/1191)
* On MySQL and MariaDB, writing a date, time, timestamp, or bytes into a JSON path now stores the same JSON as PostgreSQL and SQLite, such as `"2026-12-14T10:00:00Z"`, instead of a MySQL datetime without its offset or a base64 string. [#1200](https://github.com/laravel/rust-framework/pull/1200)
* Closed several request and WebSocket memory amplification paths: Reverb now discards untrusted `channel_data` on public channels and defers parsing until authorization succeeds; `Precognition-Validate-Only` matches field patterns without compiling a regex; JSON parsing charges non-empty objects and arrays against `LimitBody`'s key budget; multipart uploads enforce per-part header size, part count, and field-name byte limits; validation redirects bound flashed `_old_input` (and oversized `cookie` session payloads skip encryption); `Rule::allowed_keys` and `Rule::required_keys` validate array indexes numerically with a capped unexpected-key list; and validation skips recording per-item presentation maps when there are no decode failures or conflicts.
* When a list exceeds `max_items`, Laravel skips `exists` and `unique` checks for all its items, even when you add the limit with a dotted field name or Precognition selects only the items.
* Validation redirects now use the same transformed input for the form name and old input, so `transform_input` no longer runs twice for the same body when Laravel flashes it.
* Scoped route bindings now reject unrelated models instead of looking up the child without its parent. [#1103](https://github.com/laravel/rust-framework/pull/1103)
* `fresh` and `refresh` read from the write connection so a lagging replica can't return stale data after a write. [#1094](https://github.com/laravel/rust-framework/pull/1094)
* Routes now match by HTTP method, so a static path for one method no longer hides a parameterized route for another. `HEAD` requests can reach the corresponding `GET` route. [#1000](https://github.com/laravel/rust-framework/pull/1000), [#1036](https://github.com/laravel/rust-framework/pull/1036)
* `Inertia::back()` ignores cross-origin referrers. [#1012](https://github.com/laravel/rust-framework/pull/1012)
