use std::io::Write;
use std::str::FromStr;

use serde_json::{Number, Value};
use thiserror::Error;

use crate::schema::{IndexLinking, Link, Primitive};
use crate::ty::byte_display::ByteParseError;
use crate::ty::visitor::{ResolutionError, TypeResolver, TypeVisitor};
use crate::ty::{ContainerSerdeMetadata, Enum, IntegerType, LinkingScheme, Struct, Tuple, Ty};

pub type Result<T, E = EncodeError> = core::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum EncodeError {
    #[error("Core error: {0}")]
    Core(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(String),
    #[error(transparent)]
    ByteParsing(#[from] ByteParseError),
    #[error("Invalid discriminant `{discriminant}` for {type_name}")]
    InvalidDiscriminant {
        type_name: String,
        discriminant: String,
    },
    #[error("Expected {schema_type}, encountered invalid JSON value {value}")]
    InvalidType { schema_type: String, value: String },
    #[error("Invalid enum encoding: expected single variant, found object with {variants} JSON properties")]
    MalformedEnum { variants: usize },
    #[error(transparent)]
    UnresolvedType(#[from] ResolutionError),
    #[error("Expected type or field {name}, but it was not present")]
    MissingType { name: String },
    #[error("Type {container_name} did not have serde metadata present in the schema. The schema is either malformed or does not support JSON parsing.")]
    MissingMetadata { container_name: String },
    #[error("Expected an array of size {expected}, but only found {actual} elements in the JSON")]
    WrongArrayLength { expected: usize, actual: usize },
    #[error("Only array sizes that fit into u32 are supported; input contained size {0}")]
    InvalidVecLength(usize),
    #[error("The JSON contained an unexpected extra value: {value}")]
    UnusedInput { value: String },
}

pub struct Formatter<'a, W> {
    w: &'a mut W,
}

impl<'a, W> Formatter<'a, W> {
    pub fn new(w: &'a mut W) -> Self {
        Self { w }
    }
}

impl<W: std::io::Write> std::io::Write for Formatter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.w.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

pub struct EncodeVisitor<'fmt, W> {
    out: Formatter<'fmt, W>,
}

impl<'fmt, W> EncodeVisitor<'fmt, W> {
    pub fn new(f: &'fmt mut W) -> Result<Self, EncodeError> {
        Ok(Self {
            out: Formatter::new(f),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Context<L: LinkingScheme> {
    value: serde_json::Value,
    /// `None` for `Primitive` types, `Some()` for `Container`s
    current_link: L::TypeLink,
}

impl Context<IndexLinking> {
    pub fn new(input: &str, idx: usize) -> Result<Self, EncodeError> {
        Ok(Self {
            value: serde_json::from_str(input).map_err(|e| EncodeError::Json(e.to_string()))?,
            current_link: Link::ByIndex(idx),
        })
    }
}

impl<L: LinkingScheme> Context<L> {
    pub fn from_val(value: Value, link: &L::TypeLink) -> Self {
        Self {
            value,
            current_link: link.to_owned(),
        }
    }
}

macro_rules! serialize_primitive {
    ($self:ident, $val:expr, $as_fn:ident, $expected_type:ty) => {
        serialize_primitive!($self, $val, $as_fn, $expected_type, |v| {
            <$expected_type>::try_from(v).ok()
        })
    };
    ($self:ident, $val:expr, $as_fn:ident, $expected_type:ty, $map_expr:expr) => {{
        let value = $val
            .$as_fn()
            .and_then($map_expr)
            .or_else(|| {
                $val.as_str()
                    .and_then(|str_val| <$expected_type as FromStr>::from_str(str_val).ok())
            })
            .ok_or(EncodeError::InvalidType {
                schema_type: stringify!($expected_type).to_string(),
                value: $val.to_string(),
            })?;
        borsh::to_writer(&mut $self.out, &value)?;
        Ok(()) as Self::ReturnType
    }};
}

// We allow serializing floats as bytes from `0x` prefixed hex strings.
// This is to avoid precision loss when working with floats in JSON.
macro_rules! serialize_float {
    ($self:ident, $val:expr, $as_fn:ident, $expected_type:ty) => {{
        let value = $val
            .$as_fn()
            .and_then(|v| {
                #[allow(clippy::unnecessary_cast)]
                let f = v as $expected_type;
                if f.is_nan() {
                    None
                } else {
                    Some(f)
                }
            })
            .or_else(|| {
                $val.as_str().and_then(|str_val| {
                    if str_val.starts_with("0x") {
                        <$expected_type as FromHex>::from_hex(
                            str_val
                                .strip_prefix("0x")
                                .expect("impossible, we checked prefix"),
                        )
                    } else {
                        <$expected_type as FromStr>::from_str(str_val).ok()
                    }
                })
            })
            .ok_or(EncodeError::InvalidType {
                schema_type: stringify!($expected_type).to_string(),
                value: $val.to_string(),
            })?;
        borsh::to_writer(&mut $self.out, &value)?;
        Ok(()) as Self::ReturnType
    }};
}

impl<W: std::io::Write, L: LinkingScheme> TypeVisitor<L, ContainerSerdeMetadata>
    for EncodeVisitor<'_, W>
{
    type Arg = Context<L>;
    type ReturnType = Result<(), EncodeError>;
    fn visit_enum(
        &mut self,
        e: &Enum<L>,
        schema: &impl TypeResolver<LinkingScheme = L, Metadata = ContainerSerdeMetadata>,
        mut context: Context<L>,
    ) -> Self::ReturnType {
        let (discriminant, inner_value) = match context.value {
            Value::String(s) => (s, None),
            Value::Object(o) => {
                if o.len() != 1 {
                    return Err(EncodeError::MalformedEnum { variants: o.len() });
                };
                let (d, i) = o.into_iter().next().unwrap();
                (d, Some(i))
            }
            _ => {
                return Err(EncodeError::InvalidType {
                    schema_type: format!("enum {}", e.type_name),
                    value: context.value.to_string(),
                })
            }
        };

        // fetch variant metadata from context
        let serde_metadata = schema
            .maybe_resolve_metadata(&context.current_link)?
            .ok_or(EncodeError::MissingMetadata {
                container_name: e.type_name.clone(),
            })?;

        let (variant, _) = e
            .variants
            .iter()
            .zip(serde_metadata.fields_or_variants)
            .find(|(_, s)| s.name == discriminant)
            .ok_or(EncodeError::InvalidDiscriminant {
                type_name: e.type_name.clone(),
                discriminant: discriminant.to_owned(),
            })?;
        borsh::to_writer(&mut self.out, &variant.discriminant)?;

        if let Some(maybe_resolved) = &variant.value {
            let inner_type = schema.resolve_or_err(maybe_resolved)?;
            let Some(inner_value) = inner_value else {
                return Err(EncodeError::MissingType {
                    name: format!("{}.{} data", e.type_name, variant.name),
                });
            };
            context.value = inner_value;
            context.current_link = maybe_resolved.clone();
            inner_type.visit(schema, self, context)?;
        } else if let Some(extra_value) = inner_value {
            return Err(EncodeError::UnusedInput {
                value: extra_value.to_string(),
            });
        }
        Ok(())
    }
    fn visit_struct(
        &mut self,
        s: &Struct<L>,
        schema: &impl TypeResolver<LinkingScheme = L, Metadata = ContainerSerdeMetadata>,
        mut context: Context<L>,
    ) -> Self::ReturnType {
        let mut json_fields = match context.value {
            Value::Object(o) => o,
            _ => {
                return Err(EncodeError::InvalidType {
                    schema_type: format!("{} struct", s.type_name),
                    value: context.value.to_string(),
                })
            }
        };

        // fetch field metadata from context
        let serde_metadata = schema
            .maybe_resolve_metadata(&context.current_link)?
            .ok_or(EncodeError::MissingMetadata {
                container_name: s.type_name.clone(),
            })?;

        for (field, field_serde) in s.fields.iter().zip(serde_metadata.fields_or_variants) {
            // TODO: ensure skip is handled correctly

            let inner_type = schema.resolve_or_err(&field.value)?;
            let json_value = if let Some(value) = json_fields.remove(&field_serde.name) {
                value
            } else {
                // allow null values to be missing from the input
                if !matches!(inner_type, Ty::Option { .. }) {
                    return Err(EncodeError::MissingType {
                        name: format!("{}.{}", s.type_name, field.display_name),
                    });
                }
                Value::Null
            };
            context.value = json_value;
            context.current_link = field.value.clone();
            // TODO: adjust `Context` so it can return references to views over the full JSON,
            // without needing to clone. This is slightly annoying to ensure lifetimes are
            // correctly managed. Easiest solution is likely using JSON paths using value.pointer()
            inner_type.visit(schema, self, context.clone())?;
        }
        if !json_fields.is_empty() {
            return Err(EncodeError::UnusedInput {
                value: Value::Object(json_fields).to_string(),
            });
        }
        Ok(())
    }

    fn visit_tuple(
        &mut self,
        t: &Tuple<L>,
        schema: &impl TypeResolver<LinkingScheme = L, Metadata = ContainerSerdeMetadata>,
        mut context: Context<L>,
    ) -> Self::ReturnType {
        if t.fields.len() == 1 {
            // Trivial tuples aren't wrapped in JSON; forward the value directly to the inner field
            let value = t.fields.first().unwrap().value.clone();
            let inner_type = schema.resolve_or_err(&value)?;
            context.current_link = value;
            inner_type.visit(schema, self, context)
        } else {
            // iterate array, visit each type
            let arr = context.value.as_array().ok_or(EncodeError::InvalidType {
                schema_type: "array".to_string(),
                value: context.value.to_string(),
            })?;
            if arr.len() != t.fields.len() {
                return Err(EncodeError::WrongArrayLength {
                    expected: t.fields.len(),
                    actual: arr.len(),
                });
            }
            for (field, val) in t.fields.iter().zip(arr) {
                let inner_type = schema.resolve_or_err(&field.value)?;
                context.current_link = field.value.clone();
                inner_type.visit(schema, self, Context::from_val(val.clone(), &field.value))?;
            }
            Ok(())
        }
    }

    fn visit_option(
        &mut self,
        value: &L::TypeLink,
        schema: &impl TypeResolver<LinkingScheme = L, Metadata = ContainerSerdeMetadata>,
        mut context: Context<L>,
    ) -> Self::ReturnType {
        match context.value {
            Value::Null => {
                borsh::to_writer(&mut self.out, &0u8)?;
            }
            _ => {
                borsh::to_writer(&mut self.out, &1u8)?;
                context.current_link = value.clone();
                schema.resolve_or_err(value)?.visit(schema, self, context)?;
            }
        }

        Ok(())
    }

    fn visit_primitive(
        &mut self,
        p: crate::schema::Primitive,
        _schema: &impl TypeResolver<LinkingScheme = L, Metadata = ContainerSerdeMetadata>,
        context: Context<L>,
    ) -> Self::ReturnType {
        match p {
            Primitive::Float32 => serialize_float!(self, context.value, as_f64, f32),
            Primitive::Float64 => serialize_float!(self, context.value, as_f64, f64),
            Primitive::Boolean => serialize_primitive!(self, context.value, as_bool, bool),
            Primitive::Integer(int, _) => match int {
                IntegerType::i8 => serialize_primitive!(self, context.value, as_i64, i8),
                IntegerType::i16 => serialize_primitive!(self, context.value, as_i64, i16),
                IntegerType::i32 => serialize_primitive!(self, context.value, as_i64, i32),
                IntegerType::i64 => serialize_primitive!(self, context.value, as_i64, i64),
                IntegerType::i128 => {
                    serialize_primitive!(self, context.value, as_i64, i128)
                }
                IntegerType::u8 => serialize_primitive!(self, context.value, as_u64, u8),
                IntegerType::u16 => serialize_primitive!(self, context.value, as_u64, u16),
                IntegerType::u32 => serialize_primitive!(self, context.value, as_u64, u32),
                IntegerType::u64 => serialize_primitive!(self, context.value, as_u64, u64),
                IntegerType::u128 => {
                    serialize_primitive!(self, context.value, as_u64, u128)
                }
            },
            Primitive::ByteArray { len, display } => {
                let verify_len = |actual: usize| {
                    if actual != len {
                        Err(EncodeError::WrongArrayLength {
                            expected: len,
                            actual,
                        })
                    } else {
                        Ok(())
                    }
                };
                match context.value {
                    Value::Array(arr) => {
                        verify_len(arr.len())?;
                        for byte in arr {
                            serialize_primitive!(self, byte.clone(), as_u64, u8)?;
                        }
                    }
                    Value::String(str) => {
                        let arr = display.parse(&str)?;
                        verify_len(arr.len())?;
                        for byte in arr {
                            borsh::to_writer(&mut self.out, &byte)?;
                        }
                    }
                    _ => {
                        return Err(EncodeError::InvalidType {
                            schema_type: "byte array".to_string(),
                            value: context.value.to_string(),
                        })
                    }
                };
                Ok(())
            }
            Primitive::ByteVec { display } => {
                let vec = match context.value {
                    Value::Array(vec) => vec
                        .iter()
                        .map(|v| {
                            v.as_u64().and_then(|u| u8::try_from(u).ok()).ok_or(
                                EncodeError::InvalidType {
                                    schema_type: "byte".to_string(),
                                    value: v.to_string(),
                                },
                            )
                        })
                        .collect::<Result<Vec<u8>, _>>()?,
                    Value::String(str) => display.parse(&str)?,
                    _ => {
                        return Err(EncodeError::InvalidType {
                            schema_type: "byte vector".to_string(),
                            value: context.value.to_string(),
                        })
                    }
                };
                borsh::to_writer(&mut self.out, &vec)?;
                Ok(())
            }
            Primitive::String => serialize_primitive!(self, context.value, as_str, String),
            Primitive::Skip { .. } => {
                // TODO: is this always correct?
                Ok(())
            }
        }
    }

    fn visit_array(
        &mut self,
        len: &usize,
        value: &L::TypeLink,
        schema: &impl TypeResolver<LinkingScheme = L, Metadata = ContainerSerdeMetadata>,
        context: Context<L>,
    ) -> Self::ReturnType {
        let arr = context.value.as_array().ok_or(EncodeError::InvalidType {
            schema_type: "array".to_string(),
            value: context.value.to_string(),
        })?;
        if arr.len() != *len {
            return Err(EncodeError::WrongArrayLength {
                expected: *len,
                actual: arr.len(),
            });
        }
        let inner_type = schema.resolve_or_err(value)?;
        for val in arr.iter() {
            inner_type.visit(schema, self, Context::from_val(val.clone(), value))?;
        }
        Ok(())
    }

    fn visit_vec(
        &mut self,
        value: &L::TypeLink,
        schema: &impl TypeResolver<LinkingScheme = L, Metadata = ContainerSerdeMetadata>,
        context: Context<L>,
    ) -> Self::ReturnType {
        let vec = context.value.as_array().ok_or(EncodeError::InvalidType {
            schema_type: "vector".to_string(),
            value: context.value.to_string(),
        })?;
        let len = u32::try_from(vec.len()).map_err(|_| EncodeError::InvalidVecLength(vec.len()))?;
        borsh::to_writer(&mut self.out, &len)?;
        let inner_type = schema.resolve_or_err(value)?;
        for val in vec.iter() {
            inner_type.visit(schema, self, Context::from_val(val.clone(), value))?;
        }
        Ok(())
    }

    fn visit_map(
        &mut self,
        key: &L::TypeLink,
        value: &L::TypeLink,
        schema: &impl TypeResolver<LinkingScheme = L, Metadata = ContainerSerdeMetadata>,
        context: Context<L>,
    ) -> Self::ReturnType {
        let map = context.value.as_object().ok_or(EncodeError::InvalidType {
            schema_type: "map".to_string(),
            value: context.value.to_string(),
        })?;
        let len = u32::try_from(map.len()).map_err(|_| EncodeError::InvalidVecLength(map.len()))?;
        borsh::to_writer(&mut self.out, &len)?;
        let key_type = schema.resolve_or_err(key)?;
        let value_type = schema.resolve_or_err(value)?;
        let mut entries = Vec::with_capacity(map.len());
        for val in map.iter() {
            // JSON coerces all map keys to string. This makes some complex Rust types invalid for
            // JSON serialization as a map key.
            // But notably, number types are valid but still show up as a JSON string.
            let key_value = if matches!(key_type, Ty::Integer(_, _) | Ty::Float32 | Ty::Float64) {
                Value::Number(
                    Number::from_str(&val.0.clone())
                        .map_err(|e| EncodeError::Json(e.to_string()))?,
                )
            } else {
                Value::String(val.0.clone())
            };
            let mut encoded_key = Vec::new();
            key_type.visit(
                schema,
                &mut EncodeVisitor::new(&mut encoded_key)?,
                Context::from_val(key_value, key),
            )?;
            let sort_key = map_key_sort_bytes(&key_type, &encoded_key, schema)?;
            entries.push((sort_key, encoded_key, val.1));
        }
        // Borsh orders map entries by key, whereas the JSON entries are in no meaningful order (or
        // sorted by their string representation, e.g. "10" < "9").
        entries.sort_by(|(a, _, _), (b, _, _)| a.cmp(b));
        for (_, encoded_key, val) in entries {
            self.out.write_all(&encoded_key)?;
            value_type.visit(schema, self, Context::from_val(val.clone(), value))?;
        }
        Ok(())
    }
}

/// Converts the borsh encoding of a map key into bytes which, compared lexicographically, order the
/// same way as the (std or derived) `Ord` implementation of the key's Rust type.
///
/// The borsh encoding can't be compared directly because its integers are little-endian and its
/// strings and byte vectors are length-prefixed.
fn map_key_sort_bytes<L: LinkingScheme>(
    key_type: &Ty<L>,
    encoded_key: &[u8],
    schema: &impl TypeResolver<LinkingScheme = L>,
) -> Result<Vec<u8>, EncodeError> {
    Ok(match key_type {
        Ty::Integer(int, _) => {
            let mut big_endian: Vec<u8> = encoded_key.iter().rev().copied().collect();
            match int {
                // Flip the sign bit so that negative numbers sort before positive ones.
                IntegerType::i8
                | IntegerType::i16
                | IntegerType::i32
                | IntegerType::i64
                | IntegerType::i128 => big_endian[0] ^= 0x80,
                IntegerType::u8
                | IntegerType::u16
                | IntegerType::u32
                | IntegerType::u64
                | IntegerType::u128 => {}
            }
            big_endian
        }
        // Skip the u32 length prefix.
        Ty::String | Ty::ByteVec { .. } => encoded_key[4..].to_vec(),
        // Newtypes are transparent.
        Ty::Tuple(t) if t.fields.len() == 1 => {
            let inner = schema.resolve_or_err(&t.fields[0].value)?;
            map_key_sort_bytes(&inner, encoded_key, schema)?
        }
        // Skip the discriminant: JSON map keys can't be null, so the key is always `Some`.
        Ty::Option { value } => {
            let inner = schema.resolve_or_err(value)?;
            map_key_sort_bytes(&inner, &encoded_key[1..], schema)?
        }
        // Booleans, byte arrays and fieldless enums already sort by their encoding. Floats aren't
        // `Ord`, and the remaining types can't be represented as JSON map keys.
        _ => encoded_key.to_vec(),
    })
}

trait FromHex {
    fn from_hex(hex_str: &str) -> Option<Self>
    where
        Self: Sized;
}

impl FromHex for f32 {
    fn from_hex(hex_str: &str) -> Option<Self> {
        let bytes = hex::decode(hex_str).ok()?;
        if bytes.len() == 4 {
            let byte_array: [u8; 4] = bytes.try_into().ok()?;
            Some(f32::from_le_bytes(byte_array))
        } else {
            None
        }
    }
}

impl FromHex for f64 {
    fn from_hex(hex_str: &str) -> Option<Self> {
        let bytes = hex::decode(hex_str).ok()?;
        if bytes.len() == 8 {
            let byte_array: [u8; 8] = bytes.try_into().ok()?;
            Some(f64::from_le_bytes(byte_array))
        } else {
            None
        }
    }
}
