#[tokio::test]
async fn discovery_follows_first_item() {
    let base = stream(vec![
        lifecycle("response.created", "resp_1", Vec::new()),
        added(0, message("msg_1")),
    ]);
    let mut built = build("{}", Some(base), discovery(&[IN_PROGRESS, COMPLETED]), "[]");
    let mut kinds = Vec::new();
    loop {
        match built.round.next_step().await.expect("a step") {
            RoundStep::Emit(event) => kinds.push(wire(&RoundStep::Emit(event))),
            RoundStep::ExecuteTools(_) => panic!("a plain round executes no tools"),
            RoundStep::Finished => break,
        }
    }
    let wired: Vec<String> = kinds.into_iter().flatten().collect();
    assert_eq!(
        wired.join(","),
        "response.created,response.output_item.added,response.mcp_list_tools.in_progress,response.mcp_list_tools.completed"
    );
}

#[tokio::test]
async fn terminal_deferred() {
    let base = stream(vec![
        added(0, function_call("call_1")),
        lifecycle(
            "response.completed",
            "resp_initial",
            vec![function_call("call_1")],
        ),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), AUTO);
    let _forwarded = built
        .round
        .next_step()
        .await
        .expect("the item is forwarded");
    let transition = built
        .round
        .next_step()
        .await
        .expect("the completion defers");
    assert!(matches!(transition, RoundStep::ExecuteTools(_)));
    let supplied = SuppliedToolRound {
        results: vec![result("call_1")],
        pending_mcp_call_items: vec![pending()],
        follow_up: Some(Box::new(ScriptedEvents::new(vec![
            lifecycle("response.created", "resp_follow", Vec::new()),
            lifecycle("response.in_progress", "resp_follow", Vec::new()),
            added(0, message("msg_2")),
            lifecycle("response.completed", "resp_follow", vec![message("msg_2")]),
        ]))),
        failure: None,
    };
    let resumed = built
        .round
        .advance(supplied)
        .await
        .expect("the follow-up resumes");
    assert_eq!(
        wire(&resumed).as_deref(),
        Some("response.output_item.added")
    );
    assert_eq!(built.round.round_index, 1_i64);
    let final_step = built.round.next_step().await.expect("the final completion");
    let RoundStep::Emit(RoundEvent::Base(final_event)) = final_step else {
        panic!("the merged completion");
    };
    assert_eq!(
        output_types(&final_event),
        vec![String::from("mcp_call"), String::from("message")]
    );
    let end = built.round.next_step().await.expect("the round ends");
    assert!(matches!(end, RoundStep::Finished));
}

#[tokio::test]
async fn initial_response_tool_call() {
    let events = || {
        vec![
            added(0, function_call("call_1")),
            lifecycle(
                "response.completed",
                "resp_initial",
                vec![function_call("call_1")],
            ),
        ]
    };
    let mut auto = build("{}", Some(stream(events())), Vec::new(), AUTO);
    let forwarded = auto.round.next_step().await.expect("the item is forwarded");
    assert_eq!(
        wire(&forwarded).as_deref(),
        Some("response.output_item.added")
    );
    let transition = auto.round.next_step().await.expect("the completion defers");
    let RoundStep::ExecuteTools(response) = transition else {
        panic!("auto-execution hands the response to B954");
    };
    assert_eq!(response.id, "resp_initial");
    assert_eq!(auto.round.phase, Phase::ToolExecution);
    assert_eq!(collected_id(&auto.round), Some("resp_initial"));
    let mut plain = build("{}", Some(stream(events())), Vec::new(), "[]");
    let _plain_item = plain
        .round
        .next_step()
        .await
        .expect("the item is forwarded");
    let completion = plain
        .round
        .next_step()
        .await
        .expect("the completion is forwarded");
    assert_eq!(wire(&completion).as_deref(), Some("response.completed"));
    assert_eq!(plain.round.phase, Phase::ContinueInitialResponse);

    let bare_event = event(&object(vec![("type", text("response.completed"))]));
    let mut bare = build("{}", Some(stream(vec![bare_event])), Vec::new(), AUTO);
    let step = bare.round.next_step().await.expect("a bare completion");
    assert_eq!(wire(&step).as_deref(), Some("response.completed"));
    assert_eq!(bare.round.phase, Phase::ToolExecution);
}

#[tokio::test]
async fn list_tools_before_model() {
    let records = discovery(&[IN_PROGRESS, COMPLETED]);
    let base = stream(vec![
        added(0, message("msg_1")),
        lifecycle("response.created", "resp_1", Vec::new()),
    ]);
    let mut built = build("{}", Some(base), records.clone(), "[]");
    let first = built.round.next_step().await.expect("the item comes first");
    assert_eq!(wire(&first).as_deref(), Some("response.output_item.added"));
    let second = built
        .round
        .next_step()
        .await
        .expect("the in-progress record");
    assert_eq!(
        wire(&second).as_deref(),
        Some("response.mcp_list_tools.in_progress")
    );
    let third = built.round.next_step().await.expect("the completed record");
    assert_eq!(
        wire(&third).as_deref(),
        Some("response.mcp_list_tools.completed")
    );
    let fourth = built.round.next_step().await.expect("the next base event");
    assert_eq!(wire(&fourth).as_deref(), Some("response.created"));
    let end = built.round.next_step().await.expect("the base stream ends");
    assert!(matches!(end, RoundStep::Finished));
    assert_eq!(built.round.phase, Phase::Finished);
    let mut empty = build("{}", Some(stream(Vec::new())), Vec::new(), "[]");
    let ended = empty.round.next_step().await.expect("an empty stream ends");
    assert!(matches!(ended, RoundStep::Finished));
    assert_eq!(empty.round.phase, Phase::Finished);
    let mut missing = build("{}", None, records, "[]");
    missing.provider.script(ProviderAnswer::Fail(StreamError {
        status_code: None,
        message: String::from("no provider"),
    }));
    let drained = missing
        .round
        .next_step()
        .await
        .expect("the first record drains");
    assert_eq!(
        wire(&drained).as_deref(),
        Some("response.mcp_list_tools.in_progress")
    );
    let last = missing
        .round
        .next_step()
        .await
        .expect("the second record drains");
    assert_eq!(
        wire(&last).as_deref(),
        Some("response.mcp_list_tools.completed")
    );
    let missing_end = missing
        .round
        .next_step()
        .await
        .expect("the failed round ends");
    assert!(matches!(missing_end, RoundStep::Finished));
}

#[tokio::test]
async fn repair_keeps_the_first_response_id() {
    let base = stream(vec![
        added(0, message("msg_1")),
        lifecycle("response.created", "resp_a", Vec::new()),
        lifecycle("response.created", "resp_b", Vec::new()),
        lifecycle("response.created", "resp_a", Vec::new()),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), "[]");
    let _item = built.round.next_step().await.expect("the item");
    assert_eq!(created_frame(&mut built).await, Some(text("resp_a")));
    assert_eq!(created_frame(&mut built).await, Some(text("resp_a")));
    assert_eq!(created_frame(&mut built).await, Some(text("resp_a")));
    let updates = built
        .log
        .messages()
        .iter()
        .filter(|message| message.starts_with("Updating response ID from "))
        .count();
    assert_eq!(updates, 1_usize);
}

#[tokio::test]
async fn the_initial_phase_caches_the_first_response_id() {
    let base = stream(vec![
        lifecycle("response.created", "resp_early", Vec::new()),
        added(0, message("msg_1")),
        lifecycle("response.created", "resp_late", Vec::new()),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), "[]");
    assert_eq!(created_frame(&mut built).await, Some(text("resp_early")));
    let _item = built
        .round
        .next_step()
        .await
        .expect("the item is forwarded");
    assert_eq!(created_frame(&mut built).await, Some(text("resp_early")));
    assert!(
        built
            .log
            .messages()
            .contains(&String::from("Cached response ID: resp_early"))
    );
}
