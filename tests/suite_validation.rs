//! Validation rule, message, and database validation integration tests.

mod support;

mod validation;
mod validation_addresses;
mod validation_async;
mod validation_catalog;
mod validation_classic;
mod validation_comparisons;
mod validation_composition;
#[cfg(feature = "database-sqlite")]
mod validation_database;
mod validation_dates;
mod validation_datetime;
mod validation_decimals;
mod validation_membership;
mod validation_messages;
mod validation_numeric;
mod validation_patterns;
mod validation_precognition;
mod validation_rules;
mod validation_shapes;
mod validation_time;
mod validation_transforms;
