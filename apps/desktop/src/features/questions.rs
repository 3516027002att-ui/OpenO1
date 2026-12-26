//! The question broker owns the option order and the pending set. Tool
//! previews are not actionable, even when a provider echoes a question ID.
use crate::api::dto::{QuestionAnswer, UserQuestion};
use crate::api::{ApiError, Client};
use serde::Deserialize;
use std::collections::HashSet;

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn pending(client: &Client) -> Result<Vec<UserQuestion>, ApiError> {
    #[derive(Deserialize)]
    struct List {
        questions: Vec<UserQuestion>,
    }
    let list: List = client.get("/v1/questions", &[])?;
    let mut ids = HashSet::with_capacity(list.questions.len());
    for q in &list.questions {
        if !valid_id(&q.id)
            || !ids.insert(q.id.as_str())
            || q.question.trim().is_empty()
            || q.options
                .iter()
                .any(|option| option.label.trim().is_empty())
        {
            return Err(ApiError::Decode("待回答的问题格式有误，请刷新。".into()));
        }
    }
    Ok(list.questions)
}

pub fn answer(client: &Client, id: &str, answer: &QuestionAnswer) -> Result<(), ApiError> {
    #[derive(Deserialize)]
    struct Receipt {
        ok: bool,
    }
    if !valid_id(id) {
        return Err(ApiError::Invalid("问题标识无效，请刷新。".into()));
    }
    let receipt: Receipt =
        client.post_json(&format!("/v1/questions/{id}/answer"), &[], answer, None)?;
    if !receipt.ok {
        return Err(ApiError::Decode("未能确认回答，请刷新问题列表。".into()));
    }
    Ok(())
}
