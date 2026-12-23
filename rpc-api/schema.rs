//! Schemas for OpenAPI

use utoipa::{
    PartialSchema,
    openapi::{RefOr, Schema},
};

pub use thunder_orchard_types::schema::*;

pub struct OpenApi;

impl PartialSchema for OpenApi {
    fn schema() -> RefOr<Schema> {
        let obj = utoipa::openapi::Object::new();
        RefOr::T(Schema::Object(obj))
    }
}
