use crate::time::Weekday;

use super::Task;
use super::task::parse_time;

const MINUTE: usize = 0;
const HOUR: usize = 1;
const DAY_OF_MONTH: usize = 2;
const MONTH: usize = 3;
const DAY_OF_WEEK: usize = 4;

impl Task {
    /// Replace the task's schedule with a five-field cron expression, evaluated in UTC.
    ///
    /// The expression has no seconds or years field. When both the day-of-month and day-of-week
    /// fields are restricted, a day that matches either field runs the task.
    ///
    /// Fields support lists, ranges, steps, month and weekday names, and the `L`, `W`, and `#`
    /// calendar expressions, but not aliases such as `@daily`.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.call(|| async {}).cron("*/5 8-17 * * MON-FRI");
    /// });
    /// ```
    pub fn cron(&mut self, expression: impl AsRef<str>) -> &mut Self {
        match expression
            .as_ref()
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .try_into()
        {
            Ok(fields) => self.fields = fields,
            Err(_) => self.invalid = Some("cron expressions must contain exactly five fields".to_owned()),
        }
        self
    }

    /// Run every minute.
    pub fn every_minute(&mut self) -> &mut Self {
        self.field(MINUTE, "*")
    }

    /// Repeat every second within each eligible minute.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.call(|| async {}).every_second().weekdays();
    /// });
    /// ```
    pub fn every_second(&mut self) -> &mut Self {
        self.repeat_every(1)
    }

    /// Repeat every two seconds within each eligible minute.
    pub fn every_two_seconds(&mut self) -> &mut Self {
        self.repeat_every(2)
    }

    /// Repeat every five seconds within each eligible minute.
    pub fn every_five_seconds(&mut self) -> &mut Self {
        self.repeat_every(5)
    }

    /// Repeat every ten seconds within each eligible minute.
    pub fn every_ten_seconds(&mut self) -> &mut Self {
        self.repeat_every(10)
    }

    /// Repeat every fifteen seconds within each eligible minute.
    pub fn every_fifteen_seconds(&mut self) -> &mut Self {
        self.repeat_every(15)
    }

    /// Repeat every twenty seconds within each eligible minute.
    pub fn every_twenty_seconds(&mut self) -> &mut Self {
        self.repeat_every(20)
    }

    /// Repeat every thirty seconds within each eligible minute.
    pub fn every_thirty_seconds(&mut self) -> &mut Self {
        self.repeat_every(30)
    }

    fn repeat_every(&mut self, seconds: u8) -> &mut Self {
        self.repeat_seconds = Some(seconds);
        self.every_minute()
    }

    /// Run every two minutes, starting at minute zero.
    pub fn every_two_minutes(&mut self) -> &mut Self {
        self.field(MINUTE, "*/2")
    }

    /// Run every three minutes, starting at minute zero.
    pub fn every_three_minutes(&mut self) -> &mut Self {
        self.field(MINUTE, "*/3")
    }

    /// Run every four minutes, starting at minute zero.
    pub fn every_four_minutes(&mut self) -> &mut Self {
        self.field(MINUTE, "*/4")
    }

    /// Run every five minutes, starting at minute zero.
    pub fn every_five_minutes(&mut self) -> &mut Self {
        self.field(MINUTE, "*/5")
    }

    /// Run every ten minutes, starting at minute zero.
    pub fn every_ten_minutes(&mut self) -> &mut Self {
        self.field(MINUTE, "*/10")
    }

    /// Run every fifteen minutes, starting at minute zero.
    pub fn every_fifteen_minutes(&mut self) -> &mut Self {
        self.field(MINUTE, "*/15")
    }

    /// Run every thirty minutes, starting at minute zero.
    pub fn every_thirty_minutes(&mut self) -> &mut Self {
        self.field(MINUTE, "*/30")
    }

    /// Restrict the day-of-week field to Monday through Friday.
    pub fn weekdays(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "1-5")
    }

    /// Restrict the day-of-week field to Saturday and Sunday.
    pub fn weekends(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "0,6")
    }

    /// Restrict the day-of-week field to Sunday.
    pub fn sundays(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "0")
    }

    /// Restrict the day-of-week field to Monday.
    pub fn mondays(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "1")
    }

    /// Restrict the day-of-week field to Tuesday.
    pub fn tuesdays(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "2")
    }

    /// Restrict the day-of-week field to Wednesday.
    pub fn wednesdays(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "3")
    }

    /// Restrict the day-of-week field to Thursday.
    pub fn thursdays(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "4")
    }

    /// Restrict the day-of-week field to Friday.
    pub fn fridays(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "5")
    }

    /// Restrict the day-of-week field to Saturday.
    pub fn saturdays(&mut self) -> &mut Self {
        self.field(DAY_OF_WEEK, "6")
    }

    /// Run at the start of every hour.
    pub fn hourly(&mut self) -> &mut Self {
        self.hourly_at(0)
    }

    /// Run every hour at this minute, from 0 to 59.
    pub fn hourly_at(&mut self, minute: u8) -> &mut Self {
        self.field(MINUTE, minute.to_string()).field(HOUR, "*")
    }

    /// Run every two hours, at minute zero.
    pub fn every_two_hours(&mut self) -> &mut Self {
        self.field(MINUTE, "0").field(HOUR, "*/2")
    }

    /// Run every three hours, at minute zero.
    pub fn every_three_hours(&mut self) -> &mut Self {
        self.field(MINUTE, "0").field(HOUR, "*/3")
    }

    /// Run every four hours, at minute zero.
    pub fn every_four_hours(&mut self) -> &mut Self {
        self.field(MINUTE, "0").field(HOUR, "*/4")
    }

    /// Run every six hours, at minute zero.
    pub fn every_six_hours(&mut self) -> &mut Self {
        self.field(MINUTE, "0").field(HOUR, "*/6")
    }

    /// Run every day at midnight UTC.
    pub fn daily(&mut self) -> &mut Self {
        self.daily_at("00:00")
    }

    /// Run every day at a UTC `HH:MM` time.
    pub fn daily_at(&mut self, time: impl AsRef<str>) -> &mut Self {
        self.at(time)
    }

    /// Run at a UTC `HH:MM` time, keeping the expression's day and month fields.
    ///
    /// An invalid time stops the application from starting.
    pub fn at(&mut self, time: impl AsRef<str>) -> &mut Self {
        match parse_time(time.as_ref()) {
            Ok(time) => {
                self.field(MINUTE, time.minute().to_string())
                    .field(HOUR, time.hour().to_string());
            }
            Err(error) => self.invalid = Some(error),
        }
        self
    }

    /// Run at two UTC hours each day, from 0 to 23, at minute zero.
    pub fn twice_daily(&mut self, first: u8, second: u8) -> &mut Self {
        self.twice_daily_at(first, second, 0)
    }

    /// Run at two UTC hours each day, from 0 to 23, at the given minute, from 0 to 59.
    pub fn twice_daily_at(&mut self, first: u8, second: u8, minute: u8) -> &mut Self {
        self.field(MINUTE, minute.to_string())
            .field(HOUR, format!("{first},{second}"))
    }

    /// Run every Sunday at midnight.
    pub fn weekly(&mut self) -> &mut Self {
        self.daily().sundays()
    }

    /// Run weekly on `day`, at a UTC `HH:MM` time.
    ///
    /// ```
    /// use laravel::schedule::Weekday;
    ///
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.command("inspire").weekly_on(Weekday::Monday, "08:00");
    /// });
    /// ```
    pub fn weekly_on(&mut self, day: Weekday, time: impl AsRef<str>) -> &mut Self {
        self.days([day]).at(time)
    }

    /// Replace the day-of-week field with the given [`Weekday`] values.
    ///
    /// ```
    /// use laravel::schedule::Weekday;
    ///
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.command("inspire").days([Weekday::Sunday, Weekday::Wednesday]);
    /// });
    /// ```
    pub fn days(&mut self, days: impl IntoIterator<Item = Weekday>) -> &mut Self {
        self.field(DAY_OF_WEEK, list(days.into_iter().map(Weekday::to_sunday_zero_offset)))
    }

    /// Run on the first day of each month at midnight.
    pub fn monthly(&mut self) -> &mut Self {
        self.monthly_on(1, "00:00")
    }

    /// Run monthly on a day from 1 to 31, at a UTC `HH:MM` time.
    pub fn monthly_on(&mut self, day: u8, time: impl AsRef<str>) -> &mut Self {
        self.field(DAY_OF_MONTH, day.to_string()).at(time)
    }

    /// Run at midnight on the given days of each month, from 1 to 31.
    ///
    /// Chain [`at`](Self::at) to run at another time.
    ///
    /// ```
    /// laravel::Application::configure().with_schedule(|schedule, _| {
    ///     schedule.command("inspire").days_of_month([1, 15]).at("09:30");
    /// });
    /// ```
    pub fn days_of_month(&mut self, days: impl IntoIterator<Item = u8>) -> &mut Self {
        self.daily().field(DAY_OF_MONTH, list(days))
    }

    /// Run on two days of each month, at a UTC `HH:MM` time.
    pub fn twice_monthly(&mut self, first: u8, second: u8, time: impl AsRef<str>) -> &mut Self {
        self.days_of_month([first, second]).at(time)
    }

    /// Run on the last day of each month, at a UTC `HH:MM` time.
    pub fn last_day_of_month(&mut self, time: impl AsRef<str>) -> &mut Self {
        self.field(DAY_OF_MONTH, "L").at(time)
    }

    /// Run on the first day of January, April, July, and October, at midnight.
    pub fn quarterly(&mut self) -> &mut Self {
        self.quarterly_on(1, "00:00")
    }

    /// Run on a day of January, April, July, and October, at a UTC `HH:MM` time.
    pub fn quarterly_on(&mut self, day: u8, time: impl AsRef<str>) -> &mut Self {
        self.monthly_on(day, time).field(MONTH, "1,4,7,10")
    }

    /// Run on January 1st at midnight.
    pub fn yearly(&mut self) -> &mut Self {
        self.yearly_on(1, 1, "00:00")
    }

    /// Run yearly on a month from 1 to 12 and a day from 1 to 31, at a UTC `HH:MM` time.
    pub fn yearly_on(&mut self, month: u8, day: u8, time: impl AsRef<str>) -> &mut Self {
        self.monthly_on(day, time).field(MONTH, month.to_string())
    }

    fn field(&mut self, field: usize, value: impl Into<String>) -> &mut Self {
        self.fields[field] = value.into();
        self
    }
}

fn list(values: impl IntoIterator<Item = impl ToString>) -> String {
    values
        .into_iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(",")
}
