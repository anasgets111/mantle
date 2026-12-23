//! A bounds check that keeps a peer's pod away from libspa 0.10.1's `PodDeserializer` until the
//! sizes it declares agree with its bytes. That deserializer trusts them: a Choice with child size
//! 0 divides by zero, a String, Array, Object or Pointer under its minimum size underflows, a
//! Pointer that is not 4 or 8 bytes hits `panic!`, an Array's length sizes `Vec::with_capacity`
//! before any element is read, a fixed-size pod is read at its type's size whatever it declares, so
//! a Struct or Object whose children overrun its declared body underflows its remaining count, and
//! nesting recurses without a limit.
//!
//! [`readable`] walks a pod the way `deserialize_any` reads it and refuses each of those shapes at
//! any depth. Everything it admits tiles exactly: every child ends inside its parent.

use pipewire::spa::pod::deserialize::PodDeserializer;
use pipewire::spa::pod::{Pod, Value};
use pipewire::spa::sys as spa_sys;

/// Real `Props`, `Route` and `EnumRoute` objects nest four deep at most.
/// ponytail: 16 levels bound a recursion libspa leaves unbounded; upgrade: drop this walk once
/// libspa returns errors at its panic sites.
const MAX_DEPTH: u8 = 16;

/// A `param` event's pod as a value tree; `None` for an absent or undecodable one. Any PipeWire
/// client chooses these bytes, so [`readable`] vets them first.
pub(super) fn decode(param: Option<&Pod>) -> Option<Value> {
    let bytes = param?.as_bytes();
    readable(bytes).then(|| PodDeserializer::deserialize_from::<Value>(bytes).ok())?.map(|(_, value)| value)
}

/// Whether `PodDeserializer::deserialize_any` can read `bytes` without panicking.
fn readable(bytes: &[u8]) -> bool {
    pod(bytes, 0).is_some()
}

/// The bytes the deserializer consumes for the pod at the start of `bytes`, padding included.
fn pod(bytes: &[u8], depth: u8) -> Option<usize> {
    let size = word(bytes, 0)?;
    let body = bytes.get(8..8 + size)?;
    let fits = match word(bytes, 4)? as u32 {
        spa_sys::SPA_TYPE_String => size > 0,
        spa_sys::SPA_TYPE_Bytes => true,
        spa_sys::SPA_TYPE_Pointer => size == 12 || size == 16,
        spa_sys::SPA_TYPE_Array => size >= 8 && elements(word(body, 4)?, word(body, 0)?, size - 8),
        spa_sys::SPA_TYPE_Choice => {
            size >= 16 && word(body, 8)? > 0 && elements(word(body, 12)?, word(body, 8)?, size - 16)
        }
        spa_sys::SPA_TYPE_Struct => depth < MAX_DEPTH && tiles(body, depth, 0),
        spa_sys::SPA_TYPE_Object => depth < MAX_DEPTH && body.get(8..).is_some_and(|props| tiles(props, depth, 8)),
        kind => fixed_size(kind) == Some(size),
    };
    fits.then_some(8 + size.next_multiple_of(8))
}

/// Whether `body` is a run of pods, each after a `prefix` of bytes, ending exactly at its end.
fn tiles(body: &[u8], depth: u8, prefix: usize) -> bool {
    let mut at = 0;
    while at < body.len() {
        let Some(len) = body.get(at + prefix..).and_then(|rest| pod(rest, depth + 1)) else { return false };
        at += prefix + len;
    }
    at == body.len()
}

/// Whether an Array's or Choice's `len` bytes of values are whole elements the deserializer reads
/// at `child_size` each (none at size 0); it refuses a child type it cannot read anyway.
fn elements(child_type: usize, child_size: usize, len: usize) -> bool {
    fixed_size(child_type as u32) == Some(child_size) && len.is_multiple_of(child_size)
}

/// The size `deserialize_fixed_sized_pod` reads for `kind`, whatever the pod declares.
fn fixed_size(kind: u32) -> Option<usize> {
    match kind {
        spa_sys::SPA_TYPE_None => Some(0),
        spa_sys::SPA_TYPE_Bool | spa_sys::SPA_TYPE_Id | spa_sys::SPA_TYPE_Int | spa_sys::SPA_TYPE_Float => Some(4),
        spa_sys::SPA_TYPE_Long
        | spa_sys::SPA_TYPE_Double
        | spa_sys::SPA_TYPE_Rectangle
        | spa_sys::SPA_TYPE_Fraction
        | spa_sys::SPA_TYPE_Fd => Some(8),
        _ => None,
    }
}

fn word(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `decode` on `bytes` copied into 8-byte-aligned storage, as PipeWire hands pods over.
    fn decode_bytes(bytes: &[u8]) -> Option<Value> {
        let mut words = vec![0u64; bytes.len().div_ceil(8)];
        // SAFETY: `words` holds at least `bytes.len()` bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), words.as_mut_ptr().cast::<u8>(), bytes.len()) };
        // SAFETY: the u64 buffer is valid for `bytes.len()` bytes.
        let aligned = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), bytes.len()) };
        decode(Some(Pod::from_bytes(aligned).expect("Pod::from_bytes accepts the header")))
    }

    /// A pod header: size, then type, native-endian.
    fn header(size: u32, kind: u32) -> Vec<u8> {
        [size.to_ne_bytes(), kind.to_ne_bytes()].concat()
    }

    #[test]
    fn a_param_pod_whose_sizes_would_panic_the_deserializer_is_dropped_at_any_depth() {
        use spa_sys as spa;
        let choice_zero_child = [header(16, spa::SPA_TYPE_Choice), vec![0; 8], header(0, spa::SPA_TYPE_Int)].concat();
        let empty_string = header(0, spa::SPA_TYPE_String);
        let pointer_16 = [header(24, spa::SPA_TYPE_Pointer), vec![0; 24]].concat();
        // The next three reach their site only nested: `Pod::from_bytes` cuts a top-level pod to its size.
        let short_array = [header(4, spa::SPA_TYPE_Array), header(4, spa::SPA_TYPE_Int), vec![0; 8]].concat();
        let short_object = [header(4, spa::SPA_TYPE_Object), vec![0; 16]].concat();
        // A Struct declaring 8 bytes around an Int the deserializer reads as 16: its count underflows.
        let overrun_struct = [header(8, spa::SPA_TYPE_Struct), header(4, spa::SPA_TYPE_Int), vec![0; 8]].concat();
        let in_object = |value: &[u8]| {
            let size = (8 + 8 + value.len()) as u32;
            [header(size, spa::SPA_TYPE_Object), vec![0; 8], vec![0; 8], value.to_vec()].concat()
        };
        let in_struct = |value: &[u8]| [header(value.len() as u32, spa::SPA_TYPE_Struct), value.to_vec()].concat();
        for (name, pod) in [
            ("choice with child size 0", choice_zero_child.clone()),
            ("choice of None", [header(16, spa::SPA_TYPE_Choice), vec![0; 8], header(0, spa::SPA_TYPE_None)].concat()),
            ("empty string", empty_string.clone()),
            ("16-byte pointer", pointer_16),
            ("array under 8 bytes", in_struct(&short_array)),
            ("object under 8 bytes", in_struct(&short_object)),
            ("struct overrun by its child", in_struct(&overrun_struct)),
            ("choice in an object", in_object(&choice_zero_child)),
            ("string in a struct", in_struct(&[empty_string, vec![0; 8]].concat())),
            ("short array in an object", in_object(&short_array)),
        ] {
            assert_eq!(decode_bytes(&pod), None, "{name}");
        }
        let mut deep = header(0, spa::SPA_TYPE_Struct);
        let mut deep_object = [header(8, spa::SPA_TYPE_Object), vec![0; 8]].concat();
        for _ in 0..16 {
            deep = in_struct(&deep);
            deep_object = in_object(&deep_object);
        }
        assert_eq!(decode_bytes(&deep), None, "17 nested structs");
        assert_eq!(decode_bytes(&deep_object), None, "17 nested objects");
        let wide_int_array = [header(16, spa::SPA_TYPE_Array), header(8, spa::SPA_TYPE_Int), vec![0; 8]].concat();
        assert!(!readable(&wide_int_array), "array whose child size is not its type's");

        let ints = [header(32, spa::SPA_TYPE_Choice), vec![0; 8], header(4, spa::SPA_TYPE_Int), vec![0; 16]].concat();
        let pointer_8 = [header(16, spa::SPA_TYPE_Pointer), vec![0; 16]].concat();
        let none_long_double = in_struct(
            &[
                header(0, spa::SPA_TYPE_None),
                header(8, spa::SPA_TYPE_Long),
                vec![0; 8],
                header(8, spa::SPA_TYPE_Double),
                vec![0; 8],
            ]
            .concat(),
        );
        for (name, pod) in [
            ("choice of four ints", ints),
            ("8-byte pointer", pointer_8),
            ("struct of None, Long, Double", none_long_double),
            ("empty array of None", [header(8, spa::SPA_TYPE_Array), header(0, spa::SPA_TYPE_None)].concat()),
        ] {
            assert!(decode_bytes(&pod).is_some(), "{name}");
        }
    }
}
