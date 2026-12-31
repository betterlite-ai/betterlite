use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;

use super::support::{
    Harness, deployment, lock, message, object, request, response_body, settings, text,
};
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::{AsyncAnswer, AttemptScope};
use crate::router_single_calls::BatchAnswers;
use crate::router_single_calls::batch::regroup;

fn models() -> Vec<String> {
    vec![String::from("alpha"), String::from("beta")]
}

fn answer(body: Json) -> AsyncAnswer {
    AsyncAnswer::Response(Box::new(body))
}

fn body(model: &str, content: &str) -> Json {
    Json::Object(object(&[
        ("model", text(model)),
        ("content", text(content)),
    ]))
}

fn build_harness() -> Harness {
    Harness::new(settings(), deployment("place", "dep-model"), &[])
}

#[tokio::test]
async fn batch_completion_single_message_list_keeps_model_order() {
    let harness = build_harness();
    harness.fallbacks.by_model.store(true, Ordering::SeqCst);
    let messages = Json::List(vec![message("hi")]);
    let answer = harness
        .calls
        .abatch_completion(&models(), messages, &request(&[]), &AttemptScope::default())
        .await
        .expect("the batch answers");
    let BatchAnswers::Single(answers) = answer else {
        panic!("one message list answers once per model");
    };
    assert_eq!(answers.len(), 2);
    let bodies: Vec<Json> = answers
        .into_iter()
        .map(|item| response_body(item.expect("the model answers")))
        .collect();
    assert_eq!(bodies[0], body("alpha", "hi"));
    assert_eq!(bodies[1], body("beta", "hi"));
}

#[tokio::test]
async fn batch_completion_single_message_list_turns_a_failure_into_a_value() {
    let harness = build_harness();
    harness.fallbacks.by_model.store(true, Ordering::SeqCst);
    lock(&harness.fallbacks.failing_models).insert(String::from("beta"));
    let messages = Json::List(vec![message("hi")]);
    let answer = harness
        .calls
        .abatch_completion(&models(), messages, &request(&[]), &AttemptScope::default())
        .await
        .expect("the batch answers");
    let BatchAnswers::Single(answers) = answer else {
        panic!("one message list answers once per model");
    };
    assert_eq!(answers.len(), 2);
    let mut items = answers.into_iter();
    let first = items.next().expect("the first model answers");
    let second = items.next().expect("the second model answers");
    assert_eq!(
        response_body(first.expect("alpha answers")),
        body("alpha", "hi")
    );
    assert!(matches!(second, Err(GenericError::Failed(_))));
}

#[tokio::test]
async fn batch_completion_message_lists_regroup_by_list_and_keep_model_order() {
    let harness = build_harness();
    harness.fallbacks.by_model.store(true, Ordering::SeqCst);
    let messages = Json::List(vec![
        Json::List(vec![message("one")]),
        Json::List(vec![message("two")]),
    ]);
    let answer = harness
        .calls
        .abatch_completion(&models(), messages, &request(&[]), &AttemptScope::default())
        .await
        .expect("the batch answers");
    let BatchAnswers::Grouped(lists) = answer else {
        panic!("a list of message lists regroups");
    };
    assert_eq!(lists.len(), 2);
    let mut grouped = lists.into_iter();
    let first = grouped.next().expect("the first list");
    let second = grouped.next().expect("the second list");
    assert_eq!(first.len(), 2);
    assert_eq!(second.len(), 2);
    let first_bodies: Vec<Json> = first
        .into_iter()
        .map(|item| response_body(item.expect("the model answers")))
        .collect();
    assert_eq!(first_bodies[0], body("alpha", "one"));
    assert_eq!(first_bodies[1], body("beta", "one"));
    let second_bodies: Vec<Json> = second
        .into_iter()
        .map(|item| response_body(item.expect("the model answers")))
        .collect();
    assert_eq!(second_bodies[0], body("alpha", "two"));
    assert_eq!(second_bodies[1], body("beta", "two"));
}

#[tokio::test]
async fn batch_completion_message_lists_turn_failures_into_values() {
    let harness = build_harness();
    harness.fallbacks.by_model.store(true, Ordering::SeqCst);
    lock(&harness.fallbacks.failing_models).insert(String::from("beta"));
    let messages = Json::List(vec![
        Json::List(vec![message("one")]),
        Json::List(vec![message("two")]),
    ]);
    let answer = harness
        .calls
        .abatch_completion(&models(), messages, &request(&[]), &AttemptScope::default())
        .await
        .expect("the batch answers");
    let BatchAnswers::Grouped(lists) = answer else {
        panic!("a list of message lists regroups");
    };
    assert_eq!(lists.len(), 2);
    let mut grouped = lists.into_iter();
    let first = grouped.next().expect("the first list");
    let second = grouped.next().expect("the second list");
    let mut first_items = first.into_iter();
    let first_alpha = first_items.next().expect("alpha answers");
    let first_beta = first_items.next().expect("beta answers");
    let mut second_items = second.into_iter();
    let second_alpha = second_items.next().expect("alpha answers");
    let second_beta = second_items.next().expect("beta answers");
    assert_eq!(
        response_body(first_alpha.expect("alpha answers")),
        body("alpha", "one")
    );
    assert!(matches!(first_beta, Err(GenericError::Failed(_))));
    assert_eq!(
        response_body(second_alpha.expect("alpha answers")),
        body("alpha", "two")
    );
    assert!(matches!(second_beta, Err(GenericError::Failed(_))));
}

#[tokio::test]
async fn batch_regroup_puts_an_answer_without_an_index_in_the_first_list() {
    let grouped = regroup(
        2,
        vec![
            (Ok(answer(text("lost"))), None),
            (Ok(answer(text("second"))), Some(1)),
        ],
    );
    assert_eq!(grouped.len(), 2);
    let mut lists = grouped.into_iter();
    let first = lists.next().expect("the first list");
    let second = lists.next().expect("the second list");
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    let mut first_items = first.into_iter();
    assert_eq!(
        response_body(first_items.next().expect("the answer").expect("the answer")),
        text("lost")
    );
    let mut second_items = second.into_iter();
    assert_eq!(
        response_body(
            second_items
                .next()
                .expect("the answer")
                .expect("the answer")
        ),
        text("second")
    );
}

#[tokio::test]
async fn batch_regroup_puts_an_out_of_range_index_in_the_first_list() {
    let grouped = regroup(2, vec![(Ok(answer(text("lost"))), Some(2))]);
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[0].len(), 1);
    assert_eq!(grouped[1].len(), 0);
}

#[tokio::test]
async fn batch_completion_rejects_messages_of_the_wrong_type() {
    let harness = build_harness();
    let result = harness
        .calls
        .abatch_completion(
            &models(),
            text("hi"),
            &request(&[]),
            &AttemptScope::default(),
        )
        .await;
    match result {
        Ok(_) => panic!("a string is not a batch of messages"),
        Err(error) => assert_eq!(
            error.to_string(),
            "the messages argument is not a list of messages or a list of message lists"
        ),
    }
    assert!(lock(&harness.fallbacks.runs).is_empty());
}

#[tokio::test]
async fn batch_completion_rejects_a_mixed_message_list() {
    let harness = build_harness();
    let mixed = Json::List(vec![message("hi"), Json::List(vec![message("there")])]);
    let result = harness
        .calls
        .abatch_completion(&models(), mixed, &request(&[]), &AttemptScope::default())
        .await;
    match result {
        Ok(_) => panic!("a mixed list is neither batch shape"),
        Err(error) => assert_eq!(
            error.to_string(),
            "the messages argument is not a list of messages or a list of message lists"
        ),
    }
}

#[tokio::test]
async fn batch_completion_with_an_empty_message_list_still_calls_each_model() {
    let harness = build_harness();
    harness.fallbacks.by_model.store(true, Ordering::SeqCst);
    let answer = harness
        .calls
        .abatch_completion(
            &models(),
            Json::List(Vec::new()),
            &request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the batch answers");
    let BatchAnswers::Single(answers) = answer else {
        panic!("an empty list counts as one message list");
    };
    assert_eq!(answers.len(), 2);
    let bodies: Vec<Json> = answers
        .into_iter()
        .map(|item| response_body(item.expect("the model answers")))
        .collect();
    assert_eq!(bodies[0], body("alpha", ""));
    assert_eq!(bodies[1], body("beta", ""));
}
