//! Sample payloads for the config checker, derived from the stub schemas.

use serde_json::{Map, Value, json};

/// Which values a sample set picks; each set is one `mantle check` pass (ADR-0267).
#[derive(Clone, Copy, PartialEq)]
enum Set {
    /// Every array and map one entry, every enum its first variant, every boolean `true`.
    First,
    /// As `First`, but every enum its last variant and every boolean `false`.
    Alternate,
    /// As `First`, but every array and map empty.
    Empty,
    /// As `First`, but every `Option` field absent.
    Sparse,
}

const SETS: [(&str, Set); 4] =
    [("first", Set::First), ("alternate", Set::Alternate), ("empty", Set::Empty), ("sparse", Set::Sparse)];

/// Every sample set keyed by its name in [`SETS`], each holding every capability's
/// payload keyed by name, as JSON for build-time embedding.
pub fn check_samples() -> String {
    let sets: Map<String, Value> = SETS
        .into_iter()
        .map(|(name, set)| {
            let samples: Map<String, Value> = super::capability_schemas()
                .into_iter()
                .map(|(capability, payload, _)| {
                    let root = payload.as_value();
                    (capability.to_string(), sample(root, root, set, &mut Vec::new()).unwrap_or(Value::Null))
                })
                .collect();
            (name.to_string(), Value::Object(samples))
        })
        .collect();
    format!("{:#}\n", Value::Object(sets))
}

/// A value `fragment` accepts, chosen by `set`. An `Option` is `Some`; [`fill`] leaves it out for [`Set::Sparse`].
/// `None` for a type already being built above it, so a recursive type (a menu of menus) ends in
/// an empty array rather than looping.
fn sample<'a>(fragment: &'a Value, root: &'a Value, set: Set, path: &mut Vec<&'a str>) -> Option<Value> {
    // A string with a format the type cannot say, such as a colour, names a sample itself.
    if let Some(example) = fragment.get("examples").and_then(|examples| examples.get(0)) {
        return Some(example.clone());
    }
    if let Some(reference) = fragment.get("$ref").and_then(Value::as_str) {
        let name = reference.rsplit('/').next()?;
        if path.contains(&name) {
            return None;
        }
        path.push(name);
        let value = sample(root.get("$defs")?.get(name)?, root, set, path);
        path.pop();
        return value;
    }
    if let Some(value) = fragment.get("const") {
        return Some(value.clone());
    }
    if let Some(variant) = fragment.get("enum").and_then(Value::as_array).and_then(|e| pick(e, set, |v| !v.is_null())) {
        return Some(variant.clone());
    }
    // `Option<Struct>` and documented or tagged enums: a branch that is not `null`.
    if let Some(branches) = fragment.get("anyOf").or_else(|| fragment.get("oneOf")).and_then(Value::as_array) {
        return pick(branches, set, |b| b.get("type").and_then(Value::as_str) != Some("null")).and_then(|b| {
            // A tagged variant's `kind` sits in the branch, the shared fields beside `oneOf`.
            let mut value = sample(b, root, set, path)?;
            if let Some(own) = value.as_object_mut() {
                fill(own, fragment, root, set, path);
            }
            Some(value)
        });
    }
    let type_name = match fragment.get("type") {
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).find(|n| *n != "null"),
        Some(name) => name.as_str(),
        None => None,
    };
    Some(match type_name {
        Some("string") => json!("sample"),
        Some("integer") => json!(1),
        Some("number") => json!(0.5),
        Some("boolean") => json!(set != Set::Alternate),
        Some("array") if set == Set::Empty => json!([]),
        Some("array") => {
            Value::Array(fragment.get("items").and_then(|item| sample(item, root, set, path)).into_iter().collect())
        }
        Some("object") => {
            let mut object = Map::new();
            fill(&mut object, fragment, root, set, path);
            Value::Object(object)
        }
        // `serde_json::Value`: any shape, so the one every capability shares.
        _ => json!("sample"),
    })
}

/// The first variant `keep` accepts, or the last one for [`Set::Alternate`].
fn pick(variants: &[Value], set: Set, keep: impl Fn(&Value) -> bool) -> Option<&Value> {
    if set == Set::Alternate { variants.iter().rfind(|v| keep(v)) } else { variants.iter().find(|v| keep(v)) }
}

/// `fragment`'s own fields into `object`, plus one entry when it is a map outside [`Set::Empty`].
fn fill<'a>(object: &mut Map<String, Value>, fragment: &'a Value, root: &'a Value, set: Set, path: &mut Vec<&'a str>) {
    for (field, property) in fragment.get("properties").and_then(Value::as_object).into_iter().flatten() {
        if set == Set::Sparse && nullable(property) {
            continue;
        }
        object.extend(sample(property, root, set, path).map(|value| (field.clone(), value)));
    }
    if set != Set::Empty
        && let Some(value) = fragment.get("additionalProperties").and_then(|v| sample(v, root, set, path))
    {
        object.insert("sample".into(), value);
    }
}

/// Whether `property` is an `Option`, which the engine pushes as an absent key when `None`.
fn nullable(property: &Value) -> bool {
    let is_null = |ty: &Value| ty.as_str() == Some("null");
    property.get("type").and_then(Value::as_array).is_some_and(|types| types.iter().any(is_null))
        || property
            .get("anyOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| branches.iter().any(|branch| branch.get("type").is_some_and(is_null)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn samples_cover_the_roster() {
        let sets: serde_json::Value = serde_json::from_str(&super::check_samples()).unwrap();
        for (set, _) in super::SETS {
            for capability in crate::Capability::ALL {
                assert!(sets[set][capability.as_str()].is_object(), "{set} {capability}");
            }
        }
        assert_eq!(sets["first"]["appearance"]["accent"], "#3584e4", "a colour a config can paint with");
        let output = &sets["first"]["outputs"]["outputs"][0];
        for mode in [&output["mode"], &output["modes"][0], &output["saved"]["mode"]] {
            assert_eq!(*mode, "1920x1080@60.000", "a mode a config can split");
        }
        let device = |set: &str| sets[set]["audio"]["sinks"][0].clone();
        assert!(device("first")["port"].is_string() && device("sparse")["port"].is_null(), "an optional string");
        let error = |set: &str| sets[set]["network"]["connect_error"].clone();
        assert!(error("first").is_object() && error("sparse").is_null(), "an optional struct");
        assert!(device("sparse")["name"].is_string(), "a required field stays");
        assert_eq!(sets["first"]["applications"]["by_app_id"]["sample"], 1);
    }
}
