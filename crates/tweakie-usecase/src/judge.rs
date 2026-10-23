//! The judge (spec §7.2): a model scores an answer against a case's required facts and forbidden
//! claims, in [0, 1], accepting rewording. The prompt is versioned: changing it changes
//! `RUBRIC_VERSION`, which starts new baselines for judged cases.

use serde::{Deserialize, Serialize};

use crate::tree::Judge;

pub const RUBRIC_VERSION: &str = "1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Score {
    pub score: f64,
    #[serde(default)]
    pub missing_facts: Vec<String>,
    #[serde(default)]
    pub forbidden_found: Vec<String>,
    #[serde(default)]
    pub reason: String,
}

/// The question sent to the judge model. It gets no screenshot: it grades text against text.
pub fn prompt(judge: &Judge, question: &str, answer: &str) -> String {
    let list = |items: &[String]| {
        if items.is_empty() {
            "- (none)".to_owned()
        } else {
            items
                .iter()
                .map(|i| format!("- {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
    };
    format!(
        "You are grading an assistant's answer for an automated test. Do not use any tools and do \
         not answer the user's question yourself.\n\n\
         The user asked: {question}\n\n\
         <answer>\n{answer}\n</answer>\n\n\
         Required facts (each must be stated or clearly implied; rewording is fine):\n{required}\n\n\
         Forbidden claims (none may be stated or implied):\n{forbidden}\n\n\
         Score from 0 to 1: start at 1, subtract an equal share for each missing required fact, \
         and give 0 if any forbidden claim is made. Reply with only this JSON object and nothing \
         else:\n\
         {{\"score\": <number>, \"missing_facts\": [<strings>], \"forbidden_found\": [<strings>], \
         \"reason\": \"<one sentence>\"}}",
        required = list(&judge.required_facts),
        forbidden = list(&judge.forbidden_claims),
    )
}

/// Why a graded answer fails, or `None` when it passes. The score must reach `min_score`, and
/// the judge's own lists must be empty: a reply that names a missing fact or a forbidden claim
/// fails even when its number is high (an inconsistent judge, or an answer that talked it round).
pub fn failure(score: &Score, judge: &Judge) -> Option<String> {
    if !score.forbidden_found.is_empty() {
        return Some(format!(
            "judge found forbidden claims: {}",
            score.forbidden_found.join("; ")
        ));
    }
    if !score.missing_facts.is_empty() {
        return Some(format!(
            "judge found missing facts: {}",
            score.missing_facts.join("; ")
        ));
    }
    (score.score < judge.min_score).then(|| {
        format!(
            "judge scored {:.2} < {:.2}: {}",
            score.score, judge.min_score, score.reason
        )
    })
}

/// The judge's JSON, from the first `{` to the last `}` of its reply.
pub fn parse(reply: &str) -> Result<Score, String> {
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        return Err(format!("no JSON in the judge's reply: {reply}"));
    };
    let Some(json) = reply.get(start..=end).filter(|_| start <= end) else {
        return Err(format!("no JSON in the judge's reply: {reply}"));
    };
    let score: Score = serde_json::from_str(json)
        .map_err(|e| format!("the judge's JSON does not parse ({e}): {reply}"))?;
    if !(0.0..=1.0).contains(&score.score) {
        return Err(format!(
            "the judge's score {} is outside [0, 1]",
            score.score
        ));
    }
    Ok(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judge() -> Judge {
        Judge {
            required_facts: vec!["a large red circle".into()],
            forbidden_claims: vec!["a person is shown".into()],
            min_score: 0.8,
        }
    }

    #[test]
    fn the_prompt_carries_the_rubric_and_the_answer() {
        let p = prompt(&judge(), "what's in this picture?", "A big red circle.");
        assert!(p.contains("- a large red circle"));
        assert!(p.contains("- a person is shown"));
        assert!(p.contains("<answer>\nA big red circle.\n</answer>"));
    }

    #[test]
    fn listed_problems_fail_whatever_the_score() {
        let ok = Score {
            score: 0.95,
            missing_facts: vec![],
            forbidden_found: vec![],
            reason: String::new(),
        };
        assert_eq!(failure(&ok, &judge()), None);
        let forbidden = Score {
            forbidden_found: vec!["a person is shown".into()],
            ..ok.clone()
        };
        assert!(failure(&forbidden, &judge()).unwrap().contains("forbidden"));
        let missing = Score {
            missing_facts: vec!["a large red circle".into()],
            ..ok.clone()
        };
        assert!(failure(&missing, &judge()).unwrap().contains("missing"));
        let low = Score { score: 0.5, ..ok };
        assert!(failure(&low, &judge()).unwrap().contains("0.50 < 0.80"));
    }

    #[test]
    fn the_reply_json_is_found_inside_prose() {
        let s = parse(
            "Sure.\n{\"score\": 1, \"missing_facts\": [], \"forbidden_found\": [], \"reason\": \"ok\"}",
        )
        .unwrap();
        assert_eq!(s.score, 1.0);
        assert!(parse("no json here").is_err());
        assert!(
            parse("} nope {").is_err(),
            "a closing brace before the opening one"
        );
        assert!(parse("{\"score\": 3}").is_err(), "a score outside [0, 1]");
    }
}
