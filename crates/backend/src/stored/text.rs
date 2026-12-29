//! Values stored as text. `#[serde(with = "text")]` on a field stores a
//! [`Text`] in it: one value, or an `Option`, a `Vec` or a map of them. A
//! field that may be missing needs `default` beside it, even an `Option`.

use brigade_domain::access::Access;
use brigade_domain::class::Class;
use brigade_domain::effort::Effort;
use brigade_domain::harness::BuiltIn;
use brigade_domain::names;
use brigade_domain::run_id::RunId;
use brigade_domain::run_status::RunStatus;
use serde::de::{DeserializeSeed, EnumAccess, Error, VariantAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::LazyLock;

pub(crate) fn serialize<T: Text, S: Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    value.write(serializer)
}

pub(crate) fn deserialize<'de, T: Text, D: Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
    T::read(deserializer)
}

/// What is stored as text, and how it's read back.
pub(crate) trait Text: Sized {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error>;
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error>;
}

impl Text for RunId {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<RunId, D::Error> {
        RunId::parse(&String::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl<Of> Text for names::Name<Of> {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<names::Name<Of>, D::Error> {
        names::Name::parse(&String::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl Text for Access {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Access, D::Error> {
        static NAMES: LazyLock<[&str; Access::ALL.len()]> = LazyLock::new(|| Access::ALL.map(Access::as_str));
        named(deserializer, &*NAMES, Access::parse)
    }
}

impl Text for Effort {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Effort, D::Error> {
        static NAMES: LazyLock<[&str; Effort::ALL.len()]> = LazyLock::new(|| Effort::ALL.map(Effort::as_str));
        named(deserializer, &*NAMES, Effort::parse)
    }
}

impl Text for Class {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Class, D::Error> {
        static NAMES: LazyLock<[&str; Class::ALL.len()]> = LazyLock::new(|| Class::ALL.map(Class::as_str));
        named(deserializer, &*NAMES, Class::parse)
    }
}

impl Text for BuiltIn {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BuiltIn, D::Error> {
        static NAMES: LazyLock<[&str; BuiltIn::ALL.len()]> = LazyLock::new(|| BuiltIn::ALL.map(BuiltIn::name));
        named(deserializer, &*NAMES, BuiltIn::parse)
    }
}

impl Text for RunStatus {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<RunStatus, D::Error> {
        static NAMES: LazyLock<[&str; RunStatus::ALL.len()]> = LazyLock::new(|| RunStatus::ALL.map(RunStatus::as_str));
        named(deserializer, &*NAMES, RunStatus::parse)
    }
}

/// One of a fixed set of values, by its name. It's read and refused as serde
/// reads an enum of `names`.
fn named<'de, T, D: Deserializer<'de>>(
    deserializer: D,
    names: &'static [&'static str],
    parse: fn(&str) -> Option<T>,
) -> Result<T, D::Error> {
    deserializer.deserialize_enum("", names, Name { names, parse })
}

struct Name<T> {
    names: &'static [&'static str],
    parse: fn(&str) -> Option<T>,
}

impl<'de, T> Visitor<'de> for Name<T> {
    type Value = T;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a name")
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<T, A::Error> {
        let (value, rest) = data.variant_seed(self)?;
        rest.unit_variant()?;
        Ok(value)
    }

    fn visit_str<E: Error>(self, name: &str) -> Result<T, E> {
        (self.parse)(name).ok_or_else(|| E::unknown_variant(name, self.names))
    }
}

/// The name itself, looked up while the deserializer is still at it, so an
/// error points there.
impl<'de, T> DeserializeSeed<'de> for Name<T> {
    type Value = T;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<T, D::Error> {
        deserializer.deserialize_identifier(self)
    }
}

impl<T: Text> Text for Option<T> {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().map(Written).serialize(serializer)
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
        let value = Option::<Read<T>>::deserialize(deserializer)?;
        Ok(value.map(|Read(value)| value))
    }
}

impl<T: Text> Text for Vec<T> {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter().map(Written))
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<T>, D::Error> {
        let values = Vec::<Read<T>>::deserialize(deserializer)?;
        Ok(values.into_iter().map(|Read(value)| value).collect())
    }
}

impl<T: Text> Text for BTreeMap<String, T> {
    fn write<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter().map(|(key, value)| (key, Written(value))))
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, T>, D::Error> {
        let values = BTreeMap::<String, Read<T>>::deserialize(deserializer)?;
        Ok(values.into_iter().map(|(key, Read(value))| (key, value)).collect())
    }
}

/// A value inside one of serde's own collections, on its way out and in.
struct Written<'a, T>(&'a T);

impl<T: Text> Serialize for Written<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.write(serializer)
    }
}

struct Read<T>(T);

impl<'de, T: Text> Deserialize<'de> for Read<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Read<T>, D::Error> {
        T::read(deserializer).map(Read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn kept<T: Text>(values: &T) -> Value {
        super::serialize(values, serde_json::value::Serializer).unwrap()
    }

    #[test]
    fn every_value_is_stored_by_its_name() {
        assert_eq!(kept(&Access::ALL.to_vec()), json!(["read-only", "write"]));
        assert_eq!(
            kept(&Effort::ALL.to_vec()),
            json!(["low", "medium", "high", "xhigh", "max", "ultra"])
        );
        assert_eq!(
            kept(&RunStatus::ALL.to_vec()),
            json!(["waiting", "running", "done", "failed", "limited", "cancelled", "lost"])
        );
        assert_eq!(kept(&Class::ALL.to_vec()), json!(["deep", "standard", "light", "fast"]));
        assert_eq!(kept(&BuiltIn::ALL.to_vec()), json!(["claude", "codex", "agy"]));
        assert_eq!(kept(&RunId::parse("sol-0a1b2c").unwrap()), json!("sol-0a1b2c"));
    }

    #[test]
    fn a_value_is_read_as_serde_reads_an_enum() {
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        enum Derived {
            ReadOnly,
            Write,
        }

        for stored in [
            r#""read-only""#,
            r#""write""#,
            r#""ReadOnly""#,
            r#""read-only "#,
            r#""""#,
            "null",
            "1",
            "true",
            "[]",
            r#"["write"]"#,
            "{}",
            r#"{"write": null}"#,
            r#"{"write": 1}"#,
            r#"{"other": 1}"#,
            r#"{"write": null, "read-only": null}"#,
        ] {
            let derived = |read: serde_json::Result<Derived>| {
                read.map(|access| match access {
                    Derived::ReadOnly => Access::ReadOnly,
                    Derived::Write => Access::Write,
                })
                .map_err(|error| error.to_string())
            };
            let ours =
                |read: serde_json::Result<Read<Access>>| read.map(|Read(v)| v).map_err(|error| error.to_string());
            assert_eq!(
                ours(serde_json::from_str(stored)),
                derived(serde_json::from_str(stored)),
                "{stored}"
            );
            if let Ok(value) = serde_json::from_str::<Value>(stored) {
                assert_eq!(
                    ours(serde_json::from_value(value.clone())),
                    derived(serde_json::from_value(value)),
                    "{stored}, as the value a flattened field is read from"
                );
            }
        }
    }

    #[test]
    fn options_lists_and_maps_hold_values() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Fields {
            #[serde(default, with = "crate::stored::text")]
            one: Option<Effort>,
            #[serde(default, with = "crate::stored::text")]
            list: Option<Vec<Effort>>,
            #[serde(with = "crate::stored::text")]
            map: BTreeMap<String, Vec<Effort>>,
        }

        let full = json!({ "one": "low", "list": ["max", "low"], "map": { "claude": ["high"], "codex": [] } });
        let read: Fields = serde_json::from_value(full.clone()).unwrap();
        assert_eq!(
            read,
            Fields {
                one: Some(Effort::Low),
                list: Some(vec![Effort::Max, Effort::Low]),
                map: BTreeMap::from([("claude".into(), vec![Effort::High]), ("codex".into(), Vec::new())]),
            }
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), full);

        let none = json!({ "one": null, "list": null, "map": {} });
        let empty = Fields {
            one: None,
            list: None,
            map: BTreeMap::new(),
        };
        assert_eq!(serde_json::from_value::<Fields>(json!({ "map": {} })).unwrap(), empty);
        assert_eq!(serde_json::from_value::<Fields>(none.clone()).unwrap(), empty);
        assert_eq!(serde_json::to_value(&empty).unwrap(), none);
    }
}
