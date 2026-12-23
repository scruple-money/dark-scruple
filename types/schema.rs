//! Schemas for OpenAPI

use std::marker::PhantomData;

use utoipa::{
    PartialSchema, ToSchema,
    openapi::{self, RefOr, Schema},
};

pub struct SocketAddr;

impl PartialSchema for SocketAddr {
    fn schema() -> RefOr<Schema> {
        let obj = utoipa::openapi::Object::with_type(openapi::Type::String);
        RefOr::T(Schema::Object(obj))
    }
}

impl ToSchema for SocketAddr {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("net.SocketAddr")
    }
}

pub struct PeerConnectionState;

impl PartialSchema for PeerConnectionState {
    fn schema() -> RefOr<Schema> {
        let obj = utoipa::openapi::Object::with_type(openapi::Type::String);
        RefOr::T(Schema::Object(obj))
    }
}

impl ToSchema for PeerConnectionState {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("net.PeerConnectionState")
    }
}

/// Optional `T`
pub struct Optional<T>(PhantomData<T>);

impl<T> PartialSchema for Optional<T>
where
    T: PartialSchema,
{
    fn schema() -> openapi::RefOr<openapi::schema::Schema> {
        openapi::schema::OneOf::builder()
            .item(
                openapi::schema::Object::builder()
                    .schema_type(openapi::schema::Type::Null),
            )
            .item(T::schema())
            .into()
    }
}
