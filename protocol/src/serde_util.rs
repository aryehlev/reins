//! Serde helpers shared by the message types.
//!
//! Three things in the wire format need more than `#[derive]`:
//!
//! * free-form slots distinguish an absent member from `null`, so an optional slot must keep
//!   `null` as a value ([`present`]);
//! * JSON Schema accepts `17.0` wherever it accepts the integer `17`, so integer members are
//!   read leniently ([`int`], [`opt_int`]) and always written as integers;
//! * `number` members are written without a fractional part when they have none
//!   ([`float`], [`opt_float`]), so that `5` stays `5`.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, Visitor};
use serde::Serializer;

/// Largest integer every JSON implementation represents exactly: 2^53 - 1.
pub(crate) const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Deserialize a member that is present, keeping `null` as a value.
///
/// Used with `#[serde(default)]` on `Option<Value>` members: an absent member becomes `None`,
/// a member that is present becomes `Some`, including `Some(Value::Null)`.
pub(crate) fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// A non-negative integer read from any JSON number that has an integral value.
struct Integer(u64);

impl<'de> Deserialize<'de> for Integer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IntegerVisitor;

        impl Visitor<'_> for IntegerVisitor {
            type Value = Integer;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-negative integer")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Integer, E> {
                Ok(Integer(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Integer, E> {
                u64::try_from(value)
                    .map(Integer)
                    .map_err(|_| E::invalid_value(de::Unexpected::Signed(value), &self))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Integer, E> {
                // An integral float is the same JSON number as the integer. Beyond 2^53 a float
                // no longer identifies one integer, so it is refused.
                let integral =
                    value.fract() == 0.0 && value >= 0.0 && value <= MAX_SAFE_INTEGER as f64;
                if integral {
                    Ok(Integer(value as u64))
                } else {
                    Err(E::invalid_value(de::Unexpected::Float(value), &self))
                }
            }
        }

        deserializer.deserialize_any(IntegerVisitor)
    }
}

fn narrow<T, E>(value: u64) -> Result<T, E>
where
    T: TryFrom<u64>,
    E: de::Error,
{
    T::try_from(value).map_err(|_| E::custom(format_args!("integer {value} is out of range")))
}

/// Deserialize a required integer member.
pub(crate) fn int<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: TryFrom<u64>,
{
    narrow(Integer::deserialize(deserializer)?.0)
}

/// Deserialize an optional integer member. Used together with `#[serde(default)]`.
pub(crate) fn opt_int<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: TryFrom<u64>,
{
    Option::<Integer>::deserialize(deserializer)?
        .map(|integer| narrow(integer.0))
        .transpose()
}

/// Serialize a `number` member: as an integer when it has no fractional part.
pub(crate) fn float<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    let value = *value;
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER as f64 {
        if value >= 0.0 {
            serializer.serialize_u64(value as u64)
        } else {
            serializer.serialize_i64(value as i64)
        }
    } else {
        serializer.serialize_f64(value)
    }
}

/// Serialize an optional `number` member. Used together with `skip_serializing_if`.
pub(crate) fn opt_float<S: Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => float(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// Define a unit type that stands for one constant string on the wire, such as the `op` of a
/// request. It serializes as that string and deserializes from nothing else.
macro_rules! string_constant {
    ($(#[$meta:meta])* $name:ident = $value:literal) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
        pub struct $name;

        impl $name {
            /// The only value this member can have.
            pub const VALUE: &'static str = $value;
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str($value)
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct ConstantVisitor;

                impl ::serde::de::Visitor<'_> for ConstantVisitor {
                    type Value = $name;

                    fn expecting(&self, formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                        write!(formatter, "the string {:?}", $value)
                    }

                    fn visit_str<E: ::serde::de::Error>(self, value: &str) -> Result<$name, E> {
                        if value == $value {
                            Ok($name)
                        } else {
                            Err(E::invalid_value(::serde::de::Unexpected::Str(value), &self))
                        }
                    }
                }

                deserializer.deserialize_str(ConstantVisitor)
            }
        }
    };
}

pub(crate) use string_constant;

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::{json, Value};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sample {
        #[serde(deserialize_with = "super::int")]
        count: u64,
        #[serde(
            default,
            deserialize_with = "super::opt_int",
            skip_serializing_if = "Option::is_none"
        )]
        small: Option<u32>,
        #[serde(serialize_with = "super::float")]
        cost: f64,
        #[serde(
            default,
            serialize_with = "super::opt_float",
            skip_serializing_if = "Option::is_none"
        )]
        limit: Option<f64>,
        #[serde(
            default,
            deserialize_with = "super::present",
            skip_serializing_if = "Option::is_none"
        )]
        slot: Option<Value>,
    }

    string_constant! {
        /// A constant used by the tests.
        Fixed = "fixed"
    }

    #[test]
    fn integral_floats_are_integers() {
        let sample: Sample =
            serde_json::from_value(json!({"count": 17.0, "small": 3.0, "cost": 5})).unwrap();
        assert_eq!(sample.count, 17);
        assert_eq!(sample.small, Some(3));
        assert_eq!(
            serde_json::to_value(&sample).unwrap(),
            json!({"count": 17, "small": 3, "cost": 5})
        );
    }

    #[test]
    fn fractions_negatives_and_overflow_are_not_integers() {
        for bad in [
            json!(1.5),
            json!(-1),
            json!(-1.0),
            json!("1"),
            json!(null),
            json!(1e300),
        ] {
            let result: Result<Sample, _> =
                serde_json::from_value(json!({"count": bad, "cost": 0}));
            assert!(result.is_err(), "{bad} was accepted as an integer");
        }
        let result: Result<Sample, _> =
            serde_json::from_value(json!({"count": 1, "small": 4294967296u64, "cost": 0}));
        assert!(result.is_err());
    }

    #[test]
    fn numbers_keep_their_fraction_only_when_they_have_one() {
        let sample = Sample {
            count: 1,
            small: None,
            cost: 0.0088,
            limit: Some(5.0),
            slot: None,
        };
        assert_eq!(
            serde_json::to_string(&sample).unwrap(),
            r#"{"count":1,"cost":0.0088,"limit":5}"#
        );
        let sample = Sample {
            count: 1,
            small: None,
            cost: -2.0,
            limit: Some(1e300),
            slot: None,
        };
        let value = serde_json::to_value(&sample).unwrap();
        assert_eq!(value["cost"], json!(-2));
        assert!(value["cost"].is_i64());
        assert_eq!(value["limit"], json!(1e300));
        assert!(value["limit"].is_f64());
    }

    #[test]
    fn null_in_a_slot_is_a_value() {
        let absent: Sample = serde_json::from_value(json!({"count": 1, "cost": 0})).unwrap();
        assert_eq!(absent.slot, None);
        let null: Sample =
            serde_json::from_value(json!({"count": 1, "cost": 0, "slot": null})).unwrap();
        assert_eq!(null.slot, Some(Value::Null));
        assert_eq!(
            serde_json::to_value(&null).unwrap(),
            json!({"count": 1, "cost": 0, "slot": null})
        );
    }

    #[test]
    fn string_constants_accept_only_their_value() {
        assert_eq!(serde_json::to_value(Fixed).unwrap(), json!("fixed"));
        assert_eq!(
            serde_json::from_value::<Fixed>(json!("fixed")).unwrap(),
            Fixed
        );
        assert!(serde_json::from_value::<Fixed>(json!("other")).is_err());
        assert!(serde_json::from_value::<Fixed>(json!(1)).is_err());
        assert_eq!(Fixed::VALUE, "fixed");
    }
}
