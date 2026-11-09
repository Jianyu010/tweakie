use serde::de::DeserializeOwned;

/// A type a model call can return: parsed from JSON, described by a JSON Schema the request
/// carries.
pub trait Schema: DeserializeOwned {
    fn json_schema() -> serde_json::Value;
}
