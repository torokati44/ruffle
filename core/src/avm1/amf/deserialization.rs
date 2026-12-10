//! Shared AMF0 value deserialization.

use std::collections::HashSet;

use super::amf0_array_length;
use crate::avm1::globals::date::DeferredDateConstruction;
use crate::avm1::globals::date::from_amf0_with_native_constructor as date_from_amf0_with_native_constructor;
use crate::avm1::globals::date::from_deferred_amf0 as deferred_date_from_amf0;
use crate::avm1::globals::xml::from_amf0_with_prototype as xml_from_amf0;
use crate::avm1::object::parse_canonical_array_index;
use crate::avm1::{Activation, ArrayBuilder, Attribute, Object, Value};
use crate::string::{AvmString, from_utf8};
use flash_lso::types::{Element, Reference, Value as AmfValue};

pub(super) const MAX_AMF0_REFERENCES: usize = u16::MAX as usize + 1;

/// Tracks AMF0 referenceable values in wire order.
#[derive(Default)]
pub(crate) struct Amf0ReferenceCache<'gc> {
    pub(super) values: Vec<Value<'gc>>,
    date_times: Vec<Option<f64>>,
    referenced_xml_indices: HashSet<u16>,
    wire_reference_index: usize,
}

impl<'gc> Amf0ReferenceCache<'gc> {
    pub(crate) fn insert(&mut self, value: Value<'gc>) {
        self.advance_wire_reference_index();

        // AMF0 reference indices are unsigned 16-bit integers.
        if self.values.len() < MAX_AMF0_REFERENCES {
            self.values.push(value);
            self.date_times.push(None);
        }
    }

    /// Register a Date with its timestamp so LocalConnection can instantiate
    /// a distinct Date object when a later property references this slot.
    fn insert_date(&mut self, value: Value<'gc>, time: f64) {
        self.advance_wire_reference_index();

        if self.values.len() < MAX_AMF0_REFERENCES {
            self.values.push(value);
            self.date_times.push(Some(time));
        }
    }

    fn get(&self, reference: Reference) -> Option<Value<'gc>> {
        self.values.get(usize::from(reference.index())).copied()
    }

    fn date_time(&self, reference: Reference) -> Option<f64> {
        self.date_times
            .get(usize::from(reference.index()))
            .copied()
            .flatten()
    }

    /// Find XML values in this argument that have later AMF0 references.
    pub(crate) fn set_referenced_xml_indices(&mut self, value: &AmfValue) {
        let mut next_index = 0;
        let mut xml_indices = HashSet::new();
        let mut referenced_indices = HashSet::new();

        collect_amf0_references(
            value,
            true,
            &mut next_index,
            &mut xml_indices,
            &mut referenced_indices,
        );

        self.referenced_xml_indices = xml_indices
            .intersection(&referenced_indices)
            .copied()
            .collect();
    }

    fn next_xml_value_is_referenced(&self) -> bool {
        u16::try_from(self.wire_reference_index)
            .is_ok_and(|index| self.referenced_xml_indices.contains(&index))
    }

    fn skip_reference_slot(&mut self) {
        self.advance_wire_reference_index();
    }

    fn advance_wire_reference_index(&mut self) {
        self.wire_reference_index = self.wire_reference_index.saturating_add(1);
    }
}

fn register_amf0_referenceable_value(
    next_index: &mut usize,
    is_xml: bool,
    xml_indices: &mut HashSet<u16>,
) {
    let index = *next_index;
    *next_index = (*next_index).saturating_add(1);
    if is_xml && let Ok(index) = u16::try_from(index) {
        xml_indices.insert(index);
    }
}

/// Scan an AMF0 argument in reference-table order, identifying XML slots that
/// are subsequently referenced. The top-level LocalConnection ECMAArray has a
/// separate dense-entry path; nested ECMAArrays use only their named elements.
fn collect_amf0_references(
    value: &AmfValue,
    is_top_level: bool,
    next_index: &mut usize,
    xml_indices: &mut HashSet<u16>,
    referenced_indices: &mut HashSet<u16>,
) {
    match value {
        AmfValue::ECMAArray { data, .. } => {
            register_amf0_referenceable_value(next_index, false, xml_indices);

            if is_top_level {
                for value in &data.dense {
                    collect_amf0_references(
                        value,
                        false,
                        next_index,
                        xml_indices,
                        referenced_indices,
                    );
                }
            }

            for entry in &data.elements {
                collect_amf0_references(
                    entry.value(),
                    false,
                    next_index,
                    xml_indices,
                    referenced_indices,
                );
            }
        }
        AmfValue::StrictArray { values, .. } => {
            register_amf0_referenceable_value(next_index, false, xml_indices);
            for value in values {
                collect_amf0_references(value, false, next_index, xml_indices, referenced_indices);
            }
        }
        AmfValue::Object { data, .. } => {
            register_amf0_referenceable_value(next_index, false, xml_indices);
            for entry in &data.elements {
                collect_amf0_references(
                    entry.value(),
                    false,
                    next_index,
                    xml_indices,
                    referenced_indices,
                );
            }
        }
        AmfValue::Date { .. } => register_amf0_referenceable_value(next_index, false, xml_indices),
        AmfValue::XML { .. } => register_amf0_referenceable_value(next_index, true, xml_indices),
        AmfValue::Reference(reference) => {
            referenced_indices.insert(reference.index());
        }
        _ => {}
    }
}

/// Selects the Flash-specific behavior used when deserializing an AMF0 value.
#[derive(Clone, Copy)]
pub(crate) enum DeserializationContext {
    /// NetConnection remoting: XML values participate in the reference table.
    NetConnection,
    /// LocalConnection: Date references create distinct instances. Referenced
    /// XML object properties become plain objects; array entries resolve undefined.
    LocalConnection,
    /// SharedObject LSO: XML values do not participate in the reference table.
    SharedObject,
}

/// Position of a value within the current AMF0 argument.
#[derive(Clone, Copy)]
pub(super) enum DeserializationLocation {
    /// The value is the root AMF0 argument.
    TopLevel,
    /// The value is an element of an AMF0 array.
    ArrayElement,
    /// The value is a named AMF0 object or ECMA-array property.
    ObjectProperty,
}

/// Deserialize an AMF0 value using the transport's reference-table semantics.
pub(crate) fn deserialize_value<'gc>(
    activation: &mut Activation<'_, 'gc>,
    val: &AmfValue,
    reference_cache: &mut Amf0ReferenceCache<'gc>,
    deserialization_context: DeserializationContext,
    deferred_dates: &mut Vec<DeferredDateConstruction<'gc>>,
    date_constructor: Option<Object<'gc>>,
) -> Value<'gc> {
    deserialize_value_inner(
        activation,
        val,
        reference_cache,
        deserialization_context,
        deferred_dates,
        date_constructor,
        DeserializationLocation::TopLevel,
    )
}

pub(super) fn deserialize_value_inner<'gc>(
    activation: &mut Activation<'_, 'gc>,
    val: &AmfValue,
    reference_cache: &mut Amf0ReferenceCache<'gc>,
    deserialization_context: DeserializationContext,
    deferred_dates: &mut Vec<DeferredDateConstruction<'gc>>,
    date_constructor: Option<Object<'gc>>,
    location: DeserializationLocation,
) -> Value<'gc> {
    match val {
        AmfValue::Null => Value::Null,
        AmfValue::Undefined => Value::Undefined,
        AmfValue::Number(f) => (*f).into(),
        AmfValue::String(s) => Value::String(AvmString::new_utf8(activation.gc(), s)),
        AmfValue::Bool(b) => (*b).into(),
        AmfValue::ECMAArray { data, .. } => {
            let obj = ArrayBuilder::empty_with_len(activation, amf0_array_length(data.length));

            // Reserve the AMF0 slot. Nested LocalConnection array references resolve to undefined.
            reference_cache.insert(
                if matches!(
                    deserialization_context,
                    DeserializationContext::LocalConnection
                ) && !matches!(location, DeserializationLocation::TopLevel)
                {
                    Value::Undefined
                } else {
                    obj.into()
                },
            );

            let entries = data.elements.iter().map(Amf0ArrayEntry::Property);
            deserialize_array_entries(activation, obj, entries, |activation, value| {
                deserialize_value_inner(
                    activation,
                    value,
                    reference_cache,
                    deserialization_context,
                    deferred_dates,
                    date_constructor,
                    DeserializationLocation::ArrayElement,
                )
            })
        }
        AmfValue::StrictArray { values, .. } => {
            let obj = ArrayBuilder::empty_with_len(activation, amf0_array_length(values.len()));

            // Reserve the AMF0 slot. Nested LocalConnection array references resolve to undefined.
            reference_cache.insert(
                if matches!(
                    deserialization_context,
                    DeserializationContext::LocalConnection
                ) && !matches!(location, DeserializationLocation::TopLevel)
                {
                    Value::Undefined
                } else {
                    obj.into()
                },
            );

            let entries = values
                .iter()
                .enumerate()
                .map(|(index, value)| Amf0ArrayEntry::Dense { index, value });
            deserialize_array_entries(activation, obj, entries, |activation, value| {
                deserialize_value_inner(
                    activation,
                    value,
                    reference_cache,
                    deserialization_context,
                    deferred_dates,
                    date_constructor,
                    DeserializationLocation::ArrayElement,
                )
            })
        }
        AmfValue::Object { data, .. } => {
            let obj = Object::new(
                &activation.context.strings,
                Some(activation.prototypes().object),
            );

            let value: Value<'gc> = obj.into();

            // Reserve the AMF0 slot. Nested LocalConnection typed-object references
            // resolve to undefined.
            reference_cache.insert(
                if matches!(
                    deserialization_context,
                    DeserializationContext::LocalConnection
                ) && !matches!(location, DeserializationLocation::TopLevel)
                    && data.class_definition.is_some()
                {
                    Value::Undefined
                } else {
                    value
                },
            );

            deserialize_object_entries(
                activation,
                obj,
                data.elements.iter(),
                |activation, value| {
                    deserialize_value_inner(
                        activation,
                        value,
                        reference_cache,
                        deserialization_context,
                        deferred_dates,
                        date_constructor,
                        DeserializationLocation::ObjectProperty,
                    )
                },
            )
        }
        AmfValue::Date { data, .. } => {
            let value = match deserialization_context {
                DeserializationContext::LocalConnection | DeserializationContext::NetConnection => {
                    deferred_date_from_amf0(activation, data.time, deferred_dates)
                }
                DeserializationContext::SharedObject => {
                    date_from_amf0_with_native_constructor(activation, date_constructor, data.time)
                }
            };

            reference_cache.insert_date(value, data.time);
            value
        }
        AmfValue::XML { value: content, .. } => {
            // Flash creates a native XML document using the current XML prototype,
            // without invoking the script-visible XML constructor.
            let (xml_value, has_xml_prototype) = xml_from_amf0(activation, content);
            let is_referenced_object_property =
                matches!(
                    deserialization_context,
                    DeserializationContext::LocalConnection
                ) && matches!(location, DeserializationLocation::ObjectProperty)
                    && reference_cache.next_xml_value_is_referenced();

            // A LocalConnection XML value is materialized as a plain object only
            // when a later reference targets it. Unreferenced object properties
            // retain their native XML document, and array entries always remain XML.
            let value = if is_referenced_object_property {
                Object::new(
                    &activation.context.strings,
                    Some(activation.prototypes().object),
                )
                .into()
            } else {
                xml_value
            };

            match deserialization_context {
                DeserializationContext::NetConnection => reference_cache.insert(value),
                DeserializationContext::LocalConnection if is_referenced_object_property => {
                    reference_cache.insert(value);
                }
                DeserializationContext::LocalConnection if has_xml_prototype => {
                    // Array XML values occupy their AMF0 reference index, but
                    // Flash resolves references to those slots as undefined.
                    reference_cache.insert(
                        if matches!(location, DeserializationLocation::ObjectProperty) {
                            value
                        } else {
                            Value::Undefined
                        },
                    );
                }
                DeserializationContext::LocalConnection => {
                    reference_cache.skip_reference_slot();
                }
                DeserializationContext::SharedObject => {}
            }
            value
        }
        AmfValue::Reference(reference) => {
            // Flash Player creates a new Date instance for each LocalConnection
            // reference to a Date, rather than preserving object identity.
            if matches!(
                deserialization_context,
                DeserializationContext::LocalConnection
            ) && let Some(time) = reference_cache.date_time(*reference)
            {
                return deferred_date_from_amf0(activation, time, deferred_dates);
            }

            // Invalid references in malformed files resolve to undefined.
            reference_cache.get(*reference).unwrap_or(Value::Undefined)
        }
        _ => Value::Undefined,
    }
}

/// One entry in an AMF0 array, in wire order.
pub(super) enum Amf0ArrayEntry<'a> {
    Dense { index: usize, value: &'a AmfValue },
    Property(&'a Element),
}

/// Where a decoded AMF0 array entry should be stored.
enum Amf0ArrayProperty<'a> {
    Index(i32),
    Named(&'a Element),
}

/// Populate an AVM1 array using the supplied AMF0 value decoder.
pub(super) fn deserialize_array_entries<'gc, 'a>(
    activation: &mut Activation<'_, 'gc>,
    obj: Object<'gc>,
    entries: impl Iterator<Item = Amf0ArrayEntry<'a>>,
    mut deserialize_value: impl FnMut(&mut Activation<'_, 'gc>, &AmfValue) -> Value<'gc>,
) -> Value<'gc> {
    let root: Value<'gc> = obj.into();

    for entry in entries {
        let (value, property) = match entry {
            Amf0ArrayEntry::Dense { index, value } => {
                (value, Amf0ArrayProperty::Index(index as i32))
            }
            Amf0ArrayEntry::Property(entry) => {
                let property = match parse_canonical_array_index(from_utf8(entry.name()).as_ref()) {
                    Some(index) => Amf0ArrayProperty::Index(index),
                    None => Amf0ArrayProperty::Named(entry),
                };
                (entry.value(), property)
            }
        };

        let child = deserialize_value(activation, value);

        // Every supplied entry is explicit, even when its value is undefined.
        // Missing ECMA-array entries are not present in the iterator and remain holes.
        match property {
            Amf0ArrayProperty::Index(index) => {
                obj.set_element(activation, index, child)
                    .expect("Failed to set an AMF0 array element");
            }
            Amf0ArrayProperty::Named(entry) => {
                obj.define_value(
                    activation.gc(),
                    AvmString::new_utf8(activation.gc(), &entry.name),
                    child,
                    Attribute::empty(),
                );
            }
        }
    }

    root
}

/// Populate an AVM1 object using the supplied AMF0 value decoder.
pub(super) fn deserialize_object_entries<'gc, 'a>(
    activation: &mut Activation<'_, 'gc>,
    obj: Object<'gc>,
    entries: impl Iterator<Item = &'a Element>,
    mut deserialize_value: impl FnMut(&mut Activation<'_, 'gc>, &AmfValue) -> Value<'gc>,
) -> Value<'gc> {
    let root: Value<'gc> = obj.into();

    for entry in entries {
        let child = deserialize_value(activation, entry.value());
        let name = AvmString::new_utf8(activation.gc(), &entry.name);
        obj.define_value(activation.gc(), name, child, Attribute::empty());
    }

    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avm1::error::Error;
    use crate::avm1::test_utils::with_avm;

    #[test]
    fn reference_cache_stops_at_the_amf0_reference_limit() {
        with_avm(8, |_activation, _this| -> Result<(), Error> {
            let mut reference_cache = Amf0ReferenceCache::default();

            // AMF0 references use a 16-bit index, so indices 0 through 65535
            // are the complete set of representable references.
            for _ in 0..=u16::MAX {
                reference_cache.insert(Value::Undefined);
            }
            assert_eq!(reference_cache.values.len(), MAX_AMF0_REFERENCES);

            // Additional objects cannot be addressed by an AMF0 reference.
            reference_cache.insert(Value::Null);
            assert_eq!(reference_cache.values.len(), MAX_AMF0_REFERENCES);

            Ok(())
        });
    }
}
