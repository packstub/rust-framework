//! Fake data for factories, such as names, email addresses, text, numbers, and times.

use std::collections::{HashMap, HashSet};
use std::ops::{Bound, RangeBounds};
use std::sync::{Arc, Mutex, PoisonError};

use fake::Fake;
use fake::faker::address::en::{BuildingNumber, CityName, CountryCode, CountryName, PostCode, StateName, StreetName};
use fake::faker::company::en::CompanyName;
use fake::faker::internet::en::Username;
use fake::faker::lorem::en::{Paragraph, Sentence, Word};
use fake::faker::name::en::{FirstName, LastName, Name};
use fake::rand::rngs::StdRng;
use fake::rand::{Rng, RngExt, SeedableRng};

use crate::context::{Context, Internals};
use crate::numeric::{Decimal, DecimalInternals as _};
use crate::str::{Ulid, Uuid};
use crate::time::civil::Date;
use crate::time::{Timestamp, ToSpan, ZonedDateTimeArithmetic};

const EMAIL_DOMAINS: [&str; 3] = ["example.com", "example.org", "example.net"];
const ALPHANUMERICS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// A generator of random fake data for a factory's definition, states, and sequences.
///
/// ```no_run
/// # use laravel::model::{Faker, IntoCreate, create, factory, model};
/// # use laravel::time::Timestamp;
/// # #[model] pub struct User { pub id: i64, pub name: String, pub email: String, pub bio: Option<String>, pub joined_at: Timestamp }
/// #[factory(User)]
/// pub struct UserFactory;
///
/// impl UserFactory {
///     fn definition(fake: &mut Faker) -> impl IntoCreate<User> {
///         use laravel::time::ToSpan;
///
///         create!(User {
///             name: fake.name(),
///             email: fake.unique().email(),
///             bio: fake.boolean(50).then(|| fake.paragraph()),
///             joined_at: fake.past(1.year()),
///         })
///     }
/// }
/// ```
///
/// Call [`unique`](Self::unique) for values that don't repeat within the application, and
/// [`Faker::seed`] when you want repeatable values outside [`#[laravel::test]`](crate::test).
pub struct Faker {
    state: Arc<FakerState>,
}

/// The random generator and unique-value history that factories share in one application.
pub(crate) struct FakerState {
    unique: Mutex<HashMap<&'static str, HashSet<String>>>,
    rng: Mutex<SeededRng>,
}

struct SeededRng {
    rng: StdRng,
    seeded: bool,
}

impl Default for FakerState {
    fn default() -> Self {
        let seed = getrandom::u64().unwrap_or(0);
        Self {
            unique: Mutex::default(),
            rng: Mutex::new(SeededRng {
                rng: StdRng::seed_from_u64(seed),
                seeded: false,
            }),
        }
    }
}

impl std::fmt::Debug for FakerState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FakerState").finish_non_exhaustive()
    }
}

impl FakerState {
    #[cfg(test)]
    fn from_seed(seed: u64) -> Self {
        Self {
            unique: Mutex::default(),
            rng: Mutex::new(SeededRng {
                rng: StdRng::seed_from_u64(seed),
                seeded: true,
            }),
        }
    }

    pub(crate) fn seed(&self, seed: u64) {
        let mut guard = self.rng.lock().unwrap_or_else(PoisonError::into_inner);
        guard.rng = StdRng::seed_from_u64(seed);
        guard.seeded = true;
    }

    pub(crate) fn seed_default(&self, seed: u64) {
        let mut guard = self.rng.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.seeded {
            guard.rng = StdRng::seed_from_u64(seed);
            guard.seeded = true;
        }
    }

    fn with_rng<T>(&self, draw: impl FnOnce(&mut StdRng) -> T) -> T {
        let mut guard = self.rng.lock().unwrap_or_else(PoisonError::into_inner);
        draw(&mut guard.rng)
    }

    /// Records `value` for `method` and returns whether `method` hadn't returned it before.
    fn claim(&self, method: &'static str, value: &str) -> bool {
        let mut values = self.unique.lock().unwrap_or_else(PoisonError::into_inner);
        let given = values.entry(method).or_default();
        if given.contains(value) {
            return false;
        }
        given.insert(value.to_owned());
        true
    }
}

impl Faker {
    /// Returns the application's generator.
    #[track_caller]
    pub(crate) fn current() -> Self {
        Self {
            state: Arc::clone(
                &Context::expect("a model factory")
                    .part::<crate::model::Factories>()
                    .faker,
            ),
        }
    }

    /// Seeds the application's factory [`Faker`] so subsequent calls produce a repeatable sequence
    /// of values.
    ///
    /// Tests marked with [`#[laravel::test]`](crate::test) seed the faker automatically from the
    /// test's name. Call `Faker::seed` in a seeder or test when you want a specific seed:
    ///
    /// ```no_run
    /// use laravel::model::Faker;
    ///
    /// Faker::seed(42);
    /// ```
    ///
    /// # Panics
    ///
    /// Panics outside of an application context.
    #[track_caller]
    pub fn seed(seed: u64) {
        Context::expect("Faker::seed")
            .part::<crate::model::Factories>()
            .faker
            .seed(seed);
    }

    /// Returns a person's full name, such as `Ayla Hirthe`.
    pub fn name(&mut self) -> String {
        self.state.with_rng(|rng| Name().fake_with_rng(rng))
    }

    /// Returns a first name.
    pub fn first_name(&mut self) -> String {
        self.state.with_rng(|rng| FirstName().fake_with_rng(rng))
    }

    /// Returns a last name.
    pub fn last_name(&mut self) -> String {
        self.state.with_rng(|rng| LastName().fake_with_rng(rng))
    }

    /// Returns a user name, such as `ayla_hirthe`.
    pub fn user_name(&mut self) -> String {
        self.state.with_rng(|rng| Username().fake_with_rng(rng))
    }

    /// Returns an email address at `example.com`, `example.org`, or `example.net`, such as
    /// `ayla.hirthe@example.net`. These domains can't receive mail.
    pub fn email(&mut self) -> String {
        let (first, last) = self.state.with_rng(|rng| {
            (
                email_part(FirstName().fake_with_rng::<&str, _>(rng)),
                email_part(LastName().fake_with_rng::<&str, _>(rng)),
            )
        });
        let domain = self.pick(&EMAIL_DOMAINS);
        format!("{first}.{last}@{domain}")
    }

    /// Returns a lorem ipsum word.
    pub fn word(&mut self) -> String {
        self.state.with_rng(|rng| Word().fake_with_rng(rng))
    }

    /// Returns `count` lorem ipsum words separated by spaces.
    pub fn words(&mut self, count: usize) -> String {
        (0..count).map(|_| self.word()).collect::<Vec<_>>().join(" ")
    }

    /// Returns a lowercase hyphen-separated slug of three words, such as `dolor-sit-amet`.
    pub fn slug(&mut self) -> String {
        format!("{}-{}-{}", self.word(), self.word(), self.word())
    }

    /// Returns a lorem ipsum sentence of 4 to 10 words.
    pub fn sentence(&mut self) -> String {
        self.state.with_rng(|rng| Sentence(4..11).fake_with_rng(rng))
    }

    /// Returns a lorem ipsum paragraph of 3 to 6 sentences.
    pub fn paragraph(&mut self) -> String {
        self.state.with_rng(|rng| Paragraph(3..7).fake_with_rng(rng))
    }

    /// Returns `count` lorem ipsum paragraphs, separated by blank lines.
    pub fn paragraphs(&mut self, count: usize) -> String {
        (0..count).map(|_| self.paragraph()).collect::<Vec<_>>().join("\n\n")
    }

    /// Returns an integer in `range`, such as `fake.number(1..=100)`.
    ///
    /// # Panics
    ///
    /// Panics when the range is empty.
    pub fn number<T: FakeInteger>(&mut self, range: impl RangeBounds<T>) -> T {
        let (low, high) = bounds(&range);
        assert!(low <= high, "`number` needs a range with at least one value");
        T::from_wide(self.state.with_rng(|rng| rng.random_range(low..=high)))
    }

    /// Returns a [`Decimal`] in `range` with `scale` decimal places, such as
    /// `fake.decimal(1..=999, 2)`.
    ///
    /// # Panics
    ///
    /// Panics when `scale` exceeds 18, either bound of `range` is unbounded or overflows when
    /// scaled, or the range is empty.
    pub fn decimal(&mut self, range: impl RangeBounds<i64>, scale: u8) -> Decimal {
        assert!(scale <= 18, "`decimal` supports at most 18 decimal places");
        let factor = 10_i128.pow(u32::from(scale));
        let scale_bound = |bound: i64| {
            i128::from(bound)
                .checked_mul(factor)
                .expect("`decimal` range overflows when scaled")
        };
        let low = match range.start_bound() {
            Bound::Included(&low) => scale_bound(low),
            Bound::Excluded(&low) => scale_bound(low)
                .checked_add(1)
                .expect("`decimal` lower bound overflows"),
            Bound::Unbounded => panic!("`decimal` needs a bounded range such as `1..=999`"),
        };
        let high = match range.end_bound() {
            Bound::Included(&high) => scale_bound(high),
            Bound::Excluded(&high) => scale_bound(high)
                .checked_sub(1)
                .expect("`decimal` upper bound overflows"),
            Bound::Unbounded => panic!("`decimal` needs a bounded range such as `1..=999`"),
        };
        assert!(low <= high, "`decimal` needs a range with at least one value");
        let scaled = self.state.with_rng(|rng| rng.random_range(low..=high));
        Decimal::from_bigdecimal(bigdecimal::BigDecimal::new(scaled.into(), i64::from(scale)))
    }

    /// Returns a floating-point number in `range`, such as `fake.float(0.0..=5.0)`.
    ///
    /// # Panics
    ///
    /// Panics when either bound of `range` is unbounded or non-finite, or when the range is empty.
    pub fn float(&mut self, range: impl RangeBounds<f64>) -> f64 {
        let low = match range.start_bound() {
            Bound::Included(&low) => low,
            Bound::Excluded(&low) => low.next_up(),
            Bound::Unbounded => panic!("`float` needs a bounded range such as `0.0..=5.0`"),
        };
        assert!(low.is_finite(), "`float` bounds must be finite numbers");
        match range.end_bound() {
            Bound::Included(&high) => {
                assert!(high.is_finite(), "`float` bounds must be finite numbers");
                assert!(low <= high, "`float` needs a range with at least one value");
                self.state.with_rng(|rng| rng.random_range(low..=high))
            }
            Bound::Excluded(&high) => {
                assert!(high.is_finite(), "`float` bounds must be finite numbers");
                assert!(low < high, "`float` needs a range with at least one value");
                self.state.with_rng(|rng| rng.random_range(low..high))
            }
            Bound::Unbounded => panic!("`float` needs a bounded range such as `0.0..=5.0`"),
        }
    }

    /// Returns `true` `percent`% of the time, so `fake.boolean(25)` returns `true` once in four
    /// calls.
    pub fn boolean(&mut self, percent: u8) -> bool {
        self.state
            .with_rng(|rng| rng.random_ratio(u32::from(percent.min(100)), 100))
    }

    /// Returns one of `items`, such as `fake.pick(&["draft", "review", "live"])`.
    ///
    /// # Panics
    ///
    /// Panics when `items` is empty.
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        assert!(!items.is_empty(), "`pick` needs at least one item");
        &items[self.state.with_rng(|rng| rng.random_range(0..items.len()))]
    }

    /// Returns a time within `span` before [`laravel::now()`](crate::now), such as
    /// `fake.past(30.days())`.
    ///
    /// # Panics
    ///
    /// Panics when `span` reaches beyond the earliest time that a `Timestamp` can hold.
    pub fn past(&mut self, span: impl Into<ZonedDateTimeArithmetic>) -> Timestamp {
        let now = crate::now();
        let start = now
            .checked_sub(span)
            .expect("`past` takes a span within the range of times");
        self.between(start, now)
    }

    /// Returns a time within `span` after [`laravel::now()`](crate::now), such as
    /// `fake.future(1.week())`.
    ///
    /// # Panics
    ///
    /// Panics when `span` reaches beyond the latest time that a `Timestamp` can hold.
    pub fn future(&mut self, span: impl Into<ZonedDateTimeArithmetic>) -> Timestamp {
        let now = crate::now();
        let end = now
            .checked_add(span)
            .expect("`future` takes a span within the range of times");
        self.between(now, end)
    }

    /// Returns a time from `start` through `end`, in whole seconds. When no whole second falls
    /// between them, it returns `start`.
    ///
    /// Accepts either [`Timestamp`] or [`ZonedDateTime`](crate::time::ZonedDateTime).
    ///
    /// # Panics
    ///
    /// Panics when `start` is after `end`.
    pub fn between(&mut self, start: impl Into<Timestamp>, end: impl Into<Timestamp>) -> Timestamp {
        let start = start.into();
        let end = end.into();
        assert!(start <= end, "`between` requires `start` to be on or before `end`");
        // `as_second` truncates toward zero, so round a fractional start up and a fractional end down...
        let first = start.as_second() + i64::from(start.subsec_nanosecond() > 0);
        let last = end.as_second() - i64::from(end.subsec_nanosecond() < 0);
        if first > last {
            return start;
        }
        let second = self.state.with_rng(|rng| rng.random_range(first..=last));
        Timestamp::from_second(second).expect("a second between two times is a time")
    }

    /// Returns a calendar [`Date`] within `span` before today, such as
    /// `fake.past_date(30.days())`.
    ///
    /// # Panics
    ///
    /// Panics when `span` reaches beyond the earliest date that a `Date` can hold.
    pub fn past_date(&mut self, span: impl Into<ZonedDateTimeArithmetic>) -> Date {
        let now = crate::now();
        let start = now
            .checked_sub(span)
            .expect("`past_date` takes a span within the range of dates");
        self.date_between(start.date(), now.date())
    }

    /// Returns a calendar [`Date`] within `span` after today, such as
    /// `fake.future_date(1.year())`.
    ///
    /// # Panics
    ///
    /// Panics when `span` reaches beyond the latest date that a `Date` can hold.
    pub fn future_date(&mut self, span: impl Into<ZonedDateTimeArithmetic>) -> Date {
        let now = crate::now();
        let end = now
            .checked_add(span)
            .expect("`future_date` takes a span within the range of dates");
        self.date_between(now.date(), end.date())
    }

    /// Returns a calendar [`Date`] from `start` through `end`.
    ///
    /// Accepts either [`Date`] or [`ZonedDateTime`](crate::time::ZonedDateTime).
    ///
    /// # Panics
    ///
    /// Panics when `start` is after `end`.
    pub fn date_between(&mut self, start: impl Into<Date>, end: impl Into<Date>) -> Date {
        let start = start.into();
        let end = end.into();
        assert!(start <= end, "`date_between` requires `start` to be on or before `end`");
        let days = start
            .until(end)
            .expect("a span between two valid dates fits in days")
            .get_days();
        let offset = self.state.with_rng(|rng| rng.random_range(0..=days));
        start
            .checked_add(offset.days())
            .expect("a date between two valid dates is a valid date")
    }

    /// Returns a company's name.
    pub fn company(&mut self) -> String {
        self.state.with_rng(|rng| CompanyName().fake_with_rng(rng))
    }

    /// Returns a city's name.
    pub fn city(&mut self) -> String {
        self.state.with_rng(|rng| CityName().fake_with_rng(rng))
    }

    /// Returns a state name, such as `Texas`.
    pub fn state(&mut self) -> String {
        self.state.with_rng(|rng| StateName().fake_with_rng(rng))
    }

    /// Returns a postal code.
    pub fn postal_code(&mut self) -> String {
        self.state.with_rng(|rng| PostCode().fake_with_rng(rng))
    }

    /// Returns a country name.
    pub fn country(&mut self) -> String {
        self.state.with_rng(|rng| CountryName().fake_with_rng(rng))
    }

    /// Returns a two-letter ISO country code, such as `US`.
    pub fn country_code(&mut self) -> String {
        self.state.with_rng(|rng| CountryCode().fake_with_rng(rng))
    }

    /// Returns a street address, such as `4021 Cassin Lane`.
    pub fn street_address(&mut self) -> String {
        self.state.with_rng(|rng| {
            format!(
                "{} {}",
                BuildingNumber().fake_with_rng::<String, _>(rng),
                StreetName().fake_with_rng::<String, _>(rng),
            )
        })
    }

    /// Returns a phone number in the reserved 555 fiction range, such as `(412) 555-0187`.
    pub fn phone_number(&mut self) -> String {
        format!("({}) 555-{:04}", self.number(201_u16..=980), self.number(100_u16..=199))
    }

    /// Returns an HTTPS URL at `example.com`, `example.org`, or `example.net`, such as
    /// `https://dolor.example.com`.
    pub fn url(&mut self) -> String {
        format!("https://{}.{}", self.word(), self.pick(&EMAIL_DOMAINS))
    }

    /// Returns an IPv4 address in a documentation range (`192.0.2.0/24`, `198.51.100.0/24`, or
    /// `203.0.113.0/24`), such as `192.0.2.1`.
    pub fn ipv4(&mut self) -> String {
        format!(
            "{}.{}",
            self.pick(&["192.0.2", "198.51.100", "203.0.113"]),
            self.number(1_u8..=254),
        )
    }

    /// Returns an IPv6 address in the `2001:db8::/32` documentation range.
    pub fn ipv6(&mut self) -> String {
        self.state.with_rng(|rng| {
            format!(
                "2001:db8:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}",
                rng.random::<u16>(),
                rng.random::<u16>(),
                rng.random::<u16>(),
                rng.random::<u16>(),
                rng.random::<u16>(),
                rng.random::<u16>(),
            )
        })
    }

    /// Returns a random version 4 UUID.
    pub fn uuid(&mut self) -> Uuid {
        self.state.with_rng(|rng| {
            let mut bytes = [0_u8; 16];
            rng.fill_bytes(&mut bytes);
            bytes[6] = (bytes[6] & 0x0f) | 0x40;
            bytes[8] = (bytes[8] & 0x3f) | 0x80;
            Uuid::from_bytes(bytes)
        })
    }

    /// Returns a random ULID stamped with the application's current time.
    pub fn ulid(&mut self) -> Ulid {
        let ms = u64::try_from(crate::clock::system_timestamp().as_millisecond()).unwrap_or(0);
        self.state.with_rng(|rng| {
            let random = (u128::from(rng.next_u64()) << 16) | u128::from(rng.next_u32() & 0xffff);
            Ulid::from(::ulid::Ulid::from_parts(ms, random))
        })
    }

    /// Returns a random string of `length` ASCII letters and digits.
    pub fn alphanumeric(&mut self, length: usize) -> String {
        self.state.with_rng(|rng| {
            (0..length)
                .map(|_| ALPHANUMERICS[rng.random_range(0..ALPHANUMERICS.len())] as char)
                .collect()
        })
    }

    /// Returns a generator whose values don't repeat within the application, for columns with a
    /// unique index.
    ///
    /// After several repeated draws, the generator adds a number to the value, as in
    /// `ayla.hirthe.2@example.net`, so it never runs out. [`Unique::number`] and
    /// [`Unique::alphanumeric`] can't add a number, so they panic once they've returned nearly
    /// every possible value. The generator only knows the values it returned, not the rows already
    /// in the table.
    pub fn unique(&mut self) -> Unique<'_> {
        Unique(self)
    }
}

impl std::fmt::Debug for Faker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Faker").finish_non_exhaustive()
    }
}

/// Lowercases an ASCII name part for an email local-part, stripping punctuation such as apostrophes.
fn email_part(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// The generator that [`Faker::unique`] returns.
///
/// It has the methods of [`Faker`] whose values can fill a column with a unique index. Each
/// method returns a value that it hasn't returned before in the application.
#[derive(Debug)]
pub struct Unique<'a>(&'a mut Faker);

/// The number of repeated values that `unique()` draws again before it adds a number.
const DRAWS: usize = 10;

/// The number of repeated strings that `unique().alphanumeric(..)` draws again before it panics.
const ALPHANUMERIC_DRAWS: usize = 1_000;

impl Unique<'_> {
    /// Returns a person's full name.
    pub fn name(&mut self) -> String {
        self.text("name", Faker::name, |name, number| format!("{name} {number}"))
    }

    /// Returns a first name.
    pub fn first_name(&mut self) -> String {
        self.text("first_name", Faker::first_name, |name, number| {
            format!("{name} {number}")
        })
    }

    /// Returns a last name.
    pub fn last_name(&mut self) -> String {
        self.text("last_name", Faker::last_name, |name, number| format!("{name} {number}"))
    }

    /// Returns a user name.
    pub fn user_name(&mut self) -> String {
        self.text("user_name", Faker::user_name, |name, number| format!("{name}{number}"))
    }

    /// Returns an email address at `example.com`, `example.org`, or `example.net`.
    pub fn email(&mut self) -> String {
        self.text("email", Faker::email, |email, number| match email.split_once('@') {
            Some((local, domain)) => format!("{local}.{number}@{domain}"),
            None => format!("{email}.{number}"),
        })
    }

    /// Returns a lorem ipsum word.
    pub fn word(&mut self) -> String {
        self.text("word", Faker::word, |word, number| format!("{word}{number}"))
    }

    /// Returns a lowercase hyphen-separated slug of three words, such as `dolor-sit-amet`.
    pub fn slug(&mut self) -> String {
        self.text("slug", Faker::slug, |slug, number| format!("{slug}-{number}"))
    }

    /// Returns a company's name.
    pub fn company(&mut self) -> String {
        self.text("company", Faker::company, |name, number| format!("{name} {number}"))
    }

    /// Returns a phone number.
    pub fn phone_number(&mut self) -> String {
        self.text("phone_number", Faker::phone_number, |phone, number| {
            format!("{phone} x{number}")
        })
    }

    /// Returns a website's URL.
    pub fn url(&mut self) -> String {
        self.text("url", Faker::url, |url, number| format!("{url}/{number}"))
    }

    /// Returns a random string of `length` letters and digits.
    ///
    /// # Panics
    ///
    /// Panics when 1,000 draws in a row repeat strings it already returned, such as after it
    /// returned most of the 62 strings of length 1.
    pub fn alphanumeric(&mut self, length: usize) -> String {
        // A number would change the length, so draw again instead...
        for _ in 0..ALPHANUMERIC_DRAWS {
            let text = self.0.alphanumeric(length);
            if self.0.state.claim("alphanumeric", &text) {
                return text;
            }
        }
        panic!("`unique().alphanumeric({length})` gave out nearly every string of {length} characters")
    }

    /// Returns an integer in `range`.
    ///
    /// # Panics
    ///
    /// Panics when it has already returned every integer in the range.
    pub fn number<T: FakeInteger>(&mut self, range: impl RangeBounds<T>) -> T {
        let (low, high) = bounds(&range);
        assert!(
            low <= high,
            "`unique().number(..)` needs a range with at least one value"
        );
        for _ in 0..DRAWS {
            let number = self.0.number(T::from_wide(low)..=T::from_wide(high));
            if self.0.state.claim("number", &number.to_wide().to_string()) {
                return number;
            }
        }
        (low..=high)
            .find(|number| self.0.state.claim("number", &number.to_string()))
            .map(T::from_wide)
            .unwrap_or_else(|| panic!("`unique().number(..)` gave out every number from {low} to {high}"))
    }

    /// Returns a value from `make` that `method` hasn't returned before. After [`DRAWS`] repeats,
    /// `vary` adds a number to a value until the value is new.
    fn text(
        &mut self,
        method: &'static str,
        mut make: impl FnMut(&mut Faker) -> String,
        vary: impl Fn(String, usize) -> String,
    ) -> String {
        for _ in 0..DRAWS {
            let value = make(self.0);
            if self.0.state.claim(method, &value) {
                return value;
            }
        }
        let value = make(self.0);
        (2..)
            .map(|number| vary(value.clone(), number))
            .find(|value| self.0.state.claim(method, value))
            .expect("numbered values don't run out")
    }
}

/// Returns the low and high ends of `range`, both inclusive.
fn bounds<T: FakeInteger>(range: &impl RangeBounds<T>) -> (i128, i128) {
    let low = match range.start_bound() {
        Bound::Included(low) => low.to_wide(),
        Bound::Excluded(low) => low.to_wide() + 1,
        Bound::Unbounded => T::MIN,
    };
    let high = match range.end_bound() {
        Bound::Included(high) => high.to_wide(),
        Bound::Excluded(high) => high.to_wide() - 1,
        Bound::Unbounded => T::MAX,
    };
    (low, high)
}

/// An integer type that [`Faker::number`] returns.
pub trait FakeInteger: Copy + private::Sealed {}

mod private {
    pub trait Sealed {
        const MIN: i128;
        const MAX: i128;

        fn to_wide(self) -> i128;
        fn from_wide(value: i128) -> Self;
    }
}

macro_rules! fake_integers {
    ($($integer:ty),*) => { $(
        impl private::Sealed for $integer {
            const MIN: i128 = <$integer>::MIN as i128;
            const MAX: i128 = <$integer>::MAX as i128;

            fn to_wide(self) -> i128 {
                i128::from(self)
            }

            fn from_wide(value: i128) -> Self {
                <$integer>::try_from(value).expect("the value is in the range of the type")
            }
        }

        impl FakeInteger for $integer {}
    )* };
}

fake_integers!(i8, i16, i32, i64, u8, u16, u32, u64);

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn unique_alphanumeric_strings_run_out_with_a_panic() {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut fake = Faker { state: Arc::default() };
            let mut texts: Vec<String> = (0..20).map(|_| fake.unique().alphanumeric(1)).collect();
            texts.sort_unstable();
            texts.dedup();
            let ran_out = std::panic::catch_unwind(move || {
                for _ in 0..62 {
                    fake.unique().alphanumeric(1);
                }
            });
            sender.send((texts.len(), ran_out.is_err())).unwrap();
        });

        let outcome = receiver.recv_timeout(Duration::from_secs(10));
        assert_eq!(outcome, Ok((20, true)), "62 more strings of 1 character run out");
    }

    #[test]
    fn email_uses_first_and_last_name_with_safe_domains() {
        let mut fake = Faker { state: Arc::default() };
        for _ in 0..200 {
            let email = fake.email();
            let (local, domain) = email.split_once('@').expect("email contains @");
            assert!(
                matches!(domain, "example.com" | "example.org" | "example.net"),
                "unexpected domain: {domain}"
            );
            let (first, last) = local.split_once('.').expect("local part has first.last");
            assert!(!first.is_empty() && !last.is_empty());
            assert!(first.chars().all(|character| character.is_ascii_lowercase()));
            assert!(last.chars().all(|character| character.is_ascii_lowercase()));
        }
        assert_eq!(email_part("O'Reilly"), "oreilly");
    }

    #[test]
    fn slug_words_and_unique_slug_produce_lowercase_words() {
        let mut fake = Faker { state: Arc::default() };
        assert_eq!(fake.words(0), "");
        assert_eq!(fake.words(5).split(' ').count(), 5);

        let slug = fake.slug();
        let parts: Vec<&str> = slug.split('-').collect();
        assert_eq!(parts.len(), 3);
        assert!(
            parts
                .iter()
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_lowercase()))
        );

        let mut slugs: Vec<String> = (0..50).map(|_| fake.unique().slug()).collect();
        slugs.sort_unstable();
        slugs.dedup();
        assert_eq!(slugs.len(), 50);
    }

    #[test]
    fn decimal_and_float_respect_bounds_and_scale() {
        let mut fake = Faker { state: Arc::default() };
        let min: Decimal = "1.00".parse().unwrap();
        let max: Decimal = "99.00".parse().unwrap();
        for _ in 0..100 {
            let amount = fake.decimal(1..=99, 2);
            assert!(amount >= min && amount <= max, "out of range: {amount}");
            assert_eq!(amount.fractional_digit_count(), 2);
        }

        let zero = Decimal::from(0);
        let exclusive_max: Decimal = "10.00".parse().unwrap();
        for _ in 0..100 {
            let amount = fake.decimal(0..10, 2);
            assert!(amount >= zero && amount < exclusive_max);
        }

        for _ in 0..100 {
            let rating = fake.float(0.0..=5.0);
            assert!((0.0..=5.0).contains(&rating));
            let ratio = fake.float(0.0..1.0);
            assert!((0.0..1.0).contains(&ratio));
        }
    }

    #[test]
    fn timestamp_and_date_helpers_stay_within_bounds() {
        let mut fake = Faker { state: Arc::default() };
        let start = Timestamp::from_second(1_700_000_000).unwrap();
        let end = Timestamp::from_second(1_700_086_400).unwrap();
        for _ in 0..50 {
            let value = fake.between(start, end);
            assert!(value >= start && value <= end);
        }

        let start_date = crate::time::civil::date(2026, 1, 1);
        let end_date = crate::time::civil::date(2026, 1, 31);
        for _ in 0..50 {
            let value = fake.date_between(start_date, end_date);
            assert!(value >= start_date && value <= end_date);
        }
    }

    #[test]
    fn times_between_fractional_seconds_stay_within_bounds() {
        let mut fake = Faker {
            state: Arc::new(FakerState::from_seed(7)),
        };
        let start = Timestamp::new(1_700_000_000, 500_000_000).unwrap();
        let end = Timestamp::new(1_700_000_002, 250_000_000).unwrap();
        for _ in 0..50 {
            let value = fake.between(start, end);
            assert!(value >= start && value <= end, "{value} is outside {start}..={end}");
            assert_eq!(value.subsec_nanosecond(), 0);
        }

        let before_epoch = Timestamp::new(-3, -500_000_000).unwrap();
        let end = Timestamp::new(-1, -250_000_000).unwrap();
        for _ in 0..50 {
            let value = fake.between(before_epoch, end);
            assert!(
                value >= before_epoch && value <= end,
                "{value} is outside {before_epoch}..={end}"
            );
        }

        let instant = Timestamp::new(1_700_000_000, 500_000_000).unwrap();
        assert_eq!(fake.between(instant, instant), instant);
    }

    #[test]
    fn address_network_phone_and_ulid_helpers_use_safe_reserved_ranges() {
        let mut fake = Faker { state: Arc::default() };
        assert!(!fake.state().is_empty());
        assert!(!fake.postal_code().is_empty());
        assert!(!fake.country().is_empty());
        assert_eq!(fake.country_code().len(), 2);

        for _ in 0..100 {
            let url = fake.url();
            assert!(url.starts_with("https://"), "{url}");
            assert!(
                url.ends_with(".example.com") || url.ends_with(".example.org") || url.ends_with(".example.net"),
                "unexpected url: {url}"
            );

            let phone = fake.phone_number();
            assert!(phone.contains(") 555-01"), "unexpected phone: {phone}");

            let ipv4: std::net::Ipv4Addr = fake.ipv4().parse().expect("valid IPv4");
            let [a, b, c, d] = ipv4.octets();
            assert!(
                matches!((a, b, c), (192, 0, 2) | (198, 51, 100) | (203, 0, 113)) && (1..=254).contains(&d),
                "unexpected ipv4: {ipv4}"
            );

            let ipv6: std::net::Ipv6Addr = fake.ipv6().parse().expect("valid IPv6");
            assert_eq!(&ipv6.segments()[..2], &[0x2001, 0x0db8], "unexpected ipv6: {ipv6}");
        }

        assert_ne!(fake.ulid(), fake.ulid());
    }

    #[test]
    fn fakers_with_the_same_seed_produce_the_same_values() {
        let sample = |seed: u64| {
            let mut fake = Faker {
                state: Arc::new(FakerState::from_seed(seed)),
            };
            (
                fake.name(),
                fake.email(),
                fake.words(4),
                fake.sentence(),
                fake.url(),
                fake.phone_number(),
                fake.ipv4(),
                fake.ipv6(),
                fake.uuid(),
                fake.alphanumeric(12),
                fake.number(1_i64..=10_000),
            )
        };

        assert_eq!(sample(42), sample(42));
        assert_ne!(sample(42), sample(43));
    }

    #[test]
    #[should_panic(expected = "`decimal` needs a range with at least one value")]
    #[expect(clippy::reversed_empty_ranges, reason = "exercises the empty-range panic")]
    fn decimal_panics_on_empty_range() {
        let mut fake = Faker { state: Arc::default() };
        let _ = fake.decimal(10..=5, 2);
    }

    #[test]
    #[should_panic(expected = "`between` requires `start` to be on or before `end`")]
    fn between_panics_when_start_is_after_end() {
        let mut fake = Faker { state: Arc::default() };
        let start = Timestamp::from_second(200).unwrap();
        let end = Timestamp::from_second(100).unwrap();
        let _ = fake.between(start, end);
    }

    #[test]
    #[should_panic(expected = "`date_between` requires `start` to be on or before `end`")]
    fn date_between_panics_when_start_is_after_end() {
        let mut fake = Faker { state: Arc::default() };
        let _ = fake.date_between(
            crate::time::civil::date(2026, 2, 1),
            crate::time::civil::date(2026, 1, 1),
        );
    }
}
