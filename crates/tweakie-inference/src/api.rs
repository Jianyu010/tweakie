//! The facade: everything other crates may use from `tweakie-inference`.

use tweakie_contracts::Issue;

pub use crate::schema::Schema;

#[derive(Debug, Default)]
pub struct Inference;

impl Inference {
    /// `infer::<T>(prompt, images) -> T`: one model call whose answer is parsed as `T`. No client
    /// exists yet, so it returns an `Unsupported` issue.
    pub fn infer<T: Schema>(&self, prompt: &str, images: &[Vec<u8>]) -> Result<T, Issue> {
        let _ = (prompt, images);
        Err(Issue::unsupported("inference.infer"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Answer;

    impl Schema for Answer {
        fn json_schema() -> serde_json::Value {
            serde_json::json!({ "type": "null" })
        }
    }

    #[test]
    fn infer_is_unsupported_until_a_client_exists() {
        let result = Inference.infer::<Answer>("what is this?", &[]);
        assert_eq!(result.err(), Some(Issue::unsupported("inference.infer")));
    }
}
