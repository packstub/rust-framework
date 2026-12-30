//! Models tied into a cycle by `belongs_to` / `has_many`, with `belongs_to_many` between them (with
//! and without a join row), must compile well within rustc's default recursion limit. When
//! normalizing a relation's item type proves `Send` or `Sync` of the related model, each
//! `belongs_to_many` in the cycle nests another walk of it, and compile time grows exponentially
//! (#545). When proving a relation field `Send` or `Sync` walks the related model's own fields,
//! every model reachable through relations is walked, so a long enough chain of plain `belongs_to`
//! / `has_many` overflows too. This crate halves the limit, so these regressions fail here first.

#![recursion_limit = "64"]

use laravel::model::{BelongsTo, BelongsToMany, HasMany, join_row, model};

#[join_row]
pub struct Link1 {
    pub level: String,
}

#[join_row]
pub struct Link3 {
    pub level: String,
}

#[model]
pub struct M0 {
    pub id: i64,
    #[has_many(foreign_key = "m0_id")]
    pub m1s: HasMany<M1>,
    #[has_many(foreign_key = "m0_id")]
    pub m2s: HasMany<M2>,
    #[belongs_to_many(table = "links0")]
    pub linked0: BelongsToMany<M4>,
}

#[model]
pub struct M1 {
    pub id: i64,
    pub m0_id: i64,
    #[belongs_to]
    pub m0: BelongsTo<M0>,
    #[has_many(foreign_key = "m1_id")]
    pub m2s: HasMany<M2>,
    #[has_many(foreign_key = "m1_id")]
    pub m3s: HasMany<M3>,
    #[belongs_to_many]
    pub linked1: BelongsToMany<M5, Link1>,
}

#[model]
pub struct M2 {
    pub id: i64,
    pub m0_id: i64,
    #[belongs_to]
    pub m0: BelongsTo<M0>,
    pub m1_id: i64,
    #[belongs_to]
    pub m1: BelongsTo<M1>,
    #[has_many(foreign_key = "m2_id")]
    pub m3s: HasMany<M3>,
    #[has_many(foreign_key = "m2_id")]
    pub m4s: HasMany<M4>,
    #[belongs_to_many(table = "links2")]
    pub linked2: BelongsToMany<M6>,
}

#[model]
pub struct M3 {
    pub id: i64,
    pub m1_id: i64,
    #[belongs_to]
    pub m1: BelongsTo<M1>,
    pub m2_id: i64,
    #[belongs_to]
    pub m2: BelongsTo<M2>,
    #[has_many(foreign_key = "m3_id")]
    pub m4s: HasMany<M4>,
    #[has_many(foreign_key = "m3_id")]
    pub m5s: HasMany<M5>,
    #[belongs_to_many]
    pub linked3: BelongsToMany<M7, Link3>,
}

#[model]
pub struct M4 {
    pub id: i64,
    pub m2_id: i64,
    #[belongs_to]
    pub m2: BelongsTo<M2>,
    pub m3_id: i64,
    #[belongs_to]
    pub m3: BelongsTo<M3>,
    #[has_many(foreign_key = "m4_id")]
    pub m5s: HasMany<M5>,
    #[has_many(foreign_key = "m4_id")]
    pub m6s: HasMany<M6>,
}

#[model]
pub struct M5 {
    pub id: i64,
    pub m3_id: i64,
    #[belongs_to]
    pub m3: BelongsTo<M3>,
    pub m4_id: i64,
    #[belongs_to]
    pub m4: BelongsTo<M4>,
    #[has_many(foreign_key = "m5_id")]
    pub m6s: HasMany<M6>,
    #[has_many(foreign_key = "m5_id")]
    pub m7s: HasMany<M7>,
}

#[model]
pub struct M6 {
    pub id: i64,
    pub m4_id: i64,
    #[belongs_to]
    pub m4: BelongsTo<M4>,
    pub m5_id: i64,
    #[belongs_to]
    pub m5: BelongsTo<M5>,
    #[has_many(foreign_key = "m6_id")]
    pub m7s: HasMany<M7>,
    #[has_many(foreign_key = "m6_id")]
    pub m8s: HasMany<M8>,
}

#[model]
pub struct M7 {
    pub id: i64,
    pub m5_id: i64,
    #[belongs_to]
    pub m5: BelongsTo<M5>,
    pub m6_id: i64,
    #[belongs_to]
    pub m6: BelongsTo<M6>,
    #[has_many(foreign_key = "m7_id")]
    pub m8s: HasMany<M8>,
    #[has_many(foreign_key = "m7_id")]
    pub m9s: HasMany<M9>,
}

#[model]
pub struct M8 {
    pub id: i64,
    pub m6_id: i64,
    #[belongs_to]
    pub m6: BelongsTo<M6>,
    pub m7_id: i64,
    #[belongs_to]
    pub m7: BelongsTo<M7>,
    #[has_many(foreign_key = "m8_id")]
    pub m9s: HasMany<M9>,
    #[has_many(foreign_key = "m8_id")]
    pub m10s: HasMany<M10>,
}

#[model]
pub struct M9 {
    pub id: i64,
    pub m7_id: i64,
    #[belongs_to]
    pub m7: BelongsTo<M7>,
    pub m8_id: i64,
    #[belongs_to]
    pub m8: BelongsTo<M8>,
    #[has_many(foreign_key = "m9_id")]
    pub m10s: HasMany<M10>,
    #[has_many(foreign_key = "m9_id")]
    pub m11s: HasMany<M11>,
}

#[model]
pub struct M10 {
    pub id: i64,
    pub m8_id: i64,
    #[belongs_to]
    pub m8: BelongsTo<M8>,
    pub m9_id: i64,
    #[belongs_to]
    pub m9: BelongsTo<M9>,
    #[has_many(foreign_key = "m10_id")]
    pub m11s: HasMany<M11>,
}

#[model]
pub struct M11 {
    pub id: i64,
    pub m9_id: i64,
    #[belongs_to]
    pub m9: BelongsTo<M9>,
    pub m10_id: i64,
    #[belongs_to]
    pub m10: BelongsTo<M10>,
}

#[test]
fn models_in_a_relation_cycle_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<M0>();
    assert_send_sync::<M11>();
}
