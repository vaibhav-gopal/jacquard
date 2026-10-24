//! The Weft-generated API types (`schema/jacquard.weft`, `weft gen`).
//!
//! `src/gen/` is checked in whole, because `weft check --verify` compares
//! every file, but only the data types (`wbf_types.rs`: the string enums)
//! and the service types (`generated.rs`: records, request/response
//! types, message names, the service traits) are compiled. The rest
//! (axum REST adapter, dispatch, clients, WBF RPC) needs `weft-runtime`,
//! which Jacquard does not depend on; the controller routes by hand.
//!
//! What the compiled files use of Weft's runtimes is provided here: the
//! JSON codecs of Weft's wire rules (DESIGN.md §10.3 of Weft, copied from
//! `weft-runtime`), the service error and push envelope, and the WBF
//! reader traits over uninhabited table types (Jacquard never speaks WBF,
//! so those impls can't be reached).
//!
//! tend: Jacquard / Libraries / API

#![allow(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    dead_code,
    clippy::all
)]

/// The parts of `weft_wire` the generated enums implement.
pub(crate) mod weft_wire {
    use std::marker::PhantomData;

    /// A WBF table. Uninhabited: Jacquard has no WBF buffers.
    #[derive(Debug)]
    pub enum WbfTable<'a> {
        #[doc(hidden)]
        Never(std::convert::Infallible, PhantomData<&'a ()>),
    }

    /// A WBF vector. Uninhabited, like [`WbfTable`].
    #[derive(Debug)]
    pub enum WbfVector<'a> {
        #[doc(hidden)]
        Never(std::convert::Infallible, PhantomData<&'a ()>),
    }

    impl<'a> WbfTable<'a> {
        pub fn read_string(&self, _slot: usize) -> Option<&'a str> {
            match *self {
                Self::Never(never, _) => match never {},
            }
        }
    }

    impl WbfVector<'_> {
        pub fn get<T>(&self, _index: usize) -> Option<T> {
            match *self {
                Self::Never(never, _) => match never {},
            }
        }
    }

    pub trait WbfField<'a>: Sized {
        fn read_field(table: &WbfTable<'a>, slot: usize) -> Option<Self>;
    }

    pub trait WbfElem<'a>: Sized {
        fn read_elem(vector: &WbfVector<'a>, index: usize) -> Option<Self>;
    }
}

/// The parts of `weft_runtime` the generated service types use.
pub(crate) mod weft_runtime {
    /// A service failure (the generated traits' error type).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ServiceError {
        Internal(String),
    }

    impl std::fmt::Display for ServiceError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Internal(e) => f.write_str(e),
            }
        }
    }

    impl std::error::Error for ServiceError {}

    /// A server push (`event` declarations), as sent on the SSE stream.
    #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct OutgoingEnvelope {
        #[serde(rename = "type")]
        pub msg_type: String,
        pub payload: serde_json::Value,
    }

    impl OutgoingEnvelope {
        pub fn push(msg_type: &str, payload: serde_json::Value) -> Self {
            Self {
                msg_type: msg_type.to_owned(),
                payload,
            }
        }
    }

    pub fn decode_push<E: serde::de::DeserializeOwned>(
        envelope: &OutgoingEnvelope,
        msg_type: &str,
    ) -> Option<Result<E, ServiceError>> {
        (envelope.msg_type == msg_type).then(|| {
            serde_json::from_value(envelope.payload.clone())
                .map_err(|e| ServiceError::Internal(e.to_string()))
        })
    }

    /// JSON wire rules where serde's defaults differ: 64-bit integers are
    /// decimal strings (a number is accepted on read).
    pub mod json {
        use std::marker::PhantomData;

        use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

        pub trait Codec<T> {
            fn ser<S: Serializer>(value: &T, s: S) -> Result<S::Ok, S::Error>;
            fn de<'de, D: Deserializer<'de>>(d: D) -> Result<T, D::Error>;
        }

        pub fn ser<C: Codec<T>, T, S: Serializer>(value: &T, s: S) -> Result<S::Ok, S::Error> {
            C::ser(value, s)
        }

        pub fn de<'de, C: Codec<T>, T, D: Deserializer<'de>>(d: D) -> Result<T, D::Error> {
            C::de(d)
        }

        /// 64-bit integers as decimal strings.
        #[derive(Debug)]
        pub struct Int;
        /// `T?`: `null` or the value under `C`.
        #[derive(Debug)]
        pub struct Opt<C>(PhantomData<C>);

        struct SerAs<'a, C, T>(&'a T, PhantomData<C>);

        impl<C: Codec<T>, T> Serialize for SerAs<'_, C, T> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                C::ser(self.0, s)
            }
        }

        struct DeAs<C, T>(T, PhantomData<C>);

        impl<'de, C: Codec<T>, T> Deserialize<'de> for DeAs<C, T> {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                C::de(d).map(|v| Self(v, PhantomData))
            }
        }

        struct IntVisitor;

        impl de::Visitor<'_> for IntVisitor {
            type Value = i64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a 64-bit integer as a decimal string")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<i64, E> {
                v.parse()
                    .map_err(|_| E::invalid_value(de::Unexpected::Str(v), &self))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<i64, E> {
                Ok(v)
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<i64, E> {
                i64::try_from(v).map_err(|_| E::invalid_value(de::Unexpected::Unsigned(v), &self))
            }
        }

        impl Codec<i64> for Int {
            fn ser<S: Serializer>(value: &i64, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(value)
            }
            fn de<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
                d.deserialize_any(IntVisitor)
            }
        }

        impl<C: Codec<T>, T> Codec<Option<T>> for Opt<C> {
            fn ser<S: Serializer>(value: &Option<T>, s: S) -> Result<S::Ok, S::Error> {
                match value {
                    Some(v) => s.serialize_some(&SerAs::<C, T>(v, PhantomData)),
                    None => s.serialize_none(),
                }
            }
            fn de<'de, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
                Ok(Option::<DeAs<C, T>>::deserialize(d)?.map(|v| v.0))
            }
        }
    }
}

include!("gen/wbf_types.rs");

/// Records, requests, responses, message names and service traits.
pub mod generated {
    include!("gen/generated.rs");
}

pub use generated::*;
