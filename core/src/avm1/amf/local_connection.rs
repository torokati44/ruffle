//! LocalConnection-specific AMF0 deserialization behavior.

use super::amf0_array_length;
use super::deserialization::{
    Amf0ArrayEntry, Amf0ReferenceCache, DeserializationContext, DeserializationLocation,
    deserialize_array_entries, deserialize_value, deserialize_value_inner,
};
use crate::avm1::globals::date::DeferredDateConstruction;
use crate::avm1::{Activation, ArrayBuilder, Value};
use flash_lso::types::Value as AmfValue;

/// Deserialize one top-level LocalConnection argument using AMF0 references.
/// References to earlier Dates create distinct instances, matching Flash Player.
pub(crate) fn deserialize_local_connection_value<'gc>(
    activation: &mut Activation<'_, 'gc>,
    val: &AmfValue,
    deserialization_context: DeserializationContext,
    deferred_dates: &mut Vec<DeferredDateConstruction<'gc>>,
) -> Value<'gc> {
    let mut reference_cache = Amf0ReferenceCache::default();
    reference_cache.set_referenced_xml_indices(val);

    match val {
        AmfValue::ECMAArray { data, .. } => {
            let array = ArrayBuilder::empty_with_len(activation, amf0_array_length(data.length));
            let root: Value<'gc> = array.into();
            reference_cache.insert(root);

            let entries = data.elements.iter().map(Amf0ArrayEntry::Property);

            deserialize_array_entries(activation, array, entries, |activation, value| {
                deserialize_value_inner(
                    activation,
                    value,
                    &mut reference_cache,
                    deserialization_context,
                    deferred_dates,
                    None,
                    DeserializationLocation::ObjectProperty,
                )
            })
        }
        _ => deserialize_value(
            activation,
            val,
            &mut reference_cache,
            deserialization_context,
            deferred_dates,
            None,
        ),
    }
}
