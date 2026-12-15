//! Serde adapters that make byte fields a single binary value (MessagePack
//! `bin`) instead of a sequence of numbers. Use `#[serde(with =
//! "crate::remote::bytes")]` on a `Vec<u8>` and `crate::remote::bytes::option`
//! on an `Option<Vec<u8>>`.
//!
//! In JSON, which the archive and the settings use, a byte value is still an
//! array of numbers, so stored rows read and write exactly as before. A
//! decoder also accepts a sequence of numbers where it expects bytes, so a
//! peer that wrote one before this adapter existed still reads.

use std::fmt;

use serde::Serializer;
use serde::de::{self, Deserializer, SeqAccess, Visitor};

/// Writes the bytes as one binary value.
pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(bytes)
}

/// Reads a binary value, or a sequence of numbers.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    deserializer.deserialize_byte_buf(Bytes)
}

struct Bytes;

impl<'de> Visitor<'de> for Bytes {
    type Value = Vec<u8>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("bytes")
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<Vec<u8>, E> {
        Ok(value.to_vec())
    }

    fn visit_byte_buf<E: de::Error>(self, value: Vec<u8>) -> Result<Vec<u8>, E> {
        Ok(value)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
        // Never trust the claimed length: a hostile frame could claim a huge one.
        let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
        while let Some(byte) = seq.next_element()? {
            bytes.push(byte);
        }
        Ok(bytes)
    }
}

/// The same for an `Option<Vec<u8>>`.
pub mod option {
    use serde::de::Deserializer;
    use serde::{Deserialize, Serialize, Serializer};

    struct Wrap<'a>(&'a [u8]);

    impl Serialize for Wrap<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            super::serialize(self.0, serializer)
        }
    }

    struct Owned(Vec<u8>);

    impl<'de> Deserialize<'de> for Owned {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            super::deserialize(deserializer).map(Owned)
        }
    }

    pub fn serialize<S: Serializer>(
        bytes: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(bytes) => serializer.serialize_some(&Wrap(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        Ok(Option::<Owned>::deserialize(deserializer)?.map(|owned| owned.0))
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Holder {
        #[serde(with = "super")]
        plain: Vec<u8>,
        #[serde(with = "super::option")]
        maybe: Option<Vec<u8>>,
        #[serde(default, with = "super::option")]
        absent: Option<Vec<u8>>,
    }

    fn holder() -> Holder {
        Holder {
            plain: vec![0, 1, 255],
            maybe: Some(vec![9; 3]),
            absent: None,
        }
    }

    #[test]
    fn json_keeps_the_array_form() {
        let json = serde_json::to_string(&holder()).unwrap();
        assert_eq!(json, r#"{"plain":[0,1,255],"maybe":[9,9,9],"absent":null}"#);
        assert_eq!(serde_json::from_str::<Holder>(&json).unwrap(), holder());
        let missing: Holder = serde_json::from_str(r#"{"plain":[],"maybe":null}"#).unwrap();
        assert_eq!(missing.absent, None);
    }

    #[cfg(any(feature = "remote", feature = "server"))]
    #[test]
    fn messagepack_uses_bin_and_reads_sequences() {
        let encoded = rmp_serde::to_vec_named(&holder()).unwrap();
        // bin 8 marker (0xc4) with length 3 for `plain`.
        assert!(encoded.windows(2).any(|pair| pair == [0xc4, 3]));
        assert_eq!(rmp_serde::from_slice::<Holder>(&encoded).unwrap(), holder());

        #[derive(Serialize)]
        struct Old {
            plain: Vec<u8>,
            maybe: Option<Vec<u8>>,
        }
        let old = rmp_serde::to_vec_named(&Old {
            plain: vec![0, 1, 255],
            maybe: Some(vec![9; 3]),
        })
        .unwrap();
        assert_eq!(rmp_serde::from_slice::<Holder>(&old).unwrap(), holder());
    }
}
