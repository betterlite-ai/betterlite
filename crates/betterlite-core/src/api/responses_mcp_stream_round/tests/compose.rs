async fn assert_repaired_first_round(built: &mut Built) {
    let _created = built.round.next_step().await.expect("the created frame");
    let _call = built
        .round
        .next_step()
        .await
        .expect("the function call frame");
    let repaired_step = built
        .round
        .next_step()
        .await
        .expect("the wrong id is repaired");
    let RoundStep::Emit(RoundEvent::Base(repaired_event)) = repaired_step else {
        panic!("a repaired base event");
    };
    let Some(Json::Object(inner)) = field(&repaired_event, "response") else {
        panic!("a response event");
    };
    assert_eq!(inner.get("id"), Some(&text("resp_initial")));
    let _other = built.round.next_step().await.expect("the message frame");
    let transition = built
        .round
        .next_step()
        .await
        .expect("the completion defers");
    assert!(matches!(transition, RoundStep::ExecuteTools(_)));
}

#[tokio::test]
async fn round_output_offset() {
    let base = stream(vec![
        lifecycle("response.created", "resp_initial", Vec::new()),
        added(0, function_call("call_1")),
        lifecycle("response.created", "resp_wrong", Vec::new()),
        added(1, message("msg_1")),
        lifecycle(
            "response.completed",
            "resp_initial",
            vec![function_call("call_1"), message("msg_1")],
        ),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), AUTO);
    assert_repaired_first_round(&mut built).await;
    let resumed = built
        .round
        .advance(offset_advance())
        .await
        .expect("the follow-up resumes");
    assert_follow_up_frames(&mut built, resumed).await;
    assert_eq!(built.round.output_index_offset, 3_i64);
    assert_eq!(built.round.round_max_output_index, 0_i64);
    assert!(built.round.pending_mcp_call_items.is_empty());
    assert_eq!(collected_id(&built.round), Some("resp_follow"));
    assert!(!built.round.tool_results_for_response);
    assert!(built.round.collected_response.is_none() || !built.round.tool_results_for_response);
}

#[tokio::test]
async fn output_index_width_sets_offset() {
    let base = stream(vec![
        added(0, function_call("call_1")),
        added(3, message("msg_1")),
        lifecycle(
            "response.completed",
            "resp_initial",
            vec![function_call("call_1"), message("msg_1")],
        ),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), AUTO);
    let _call_item = built.round.next_step().await.expect("the call item");
    let _wide_item = built.round.next_step().await.expect("the wide item");
    let _completion = built
        .round
        .next_step()
        .await
        .expect("the completion defers");
    let _round_end = built
        .round
        .advance(SuppliedToolRound {
            results: vec![result("call_1")],
            pending_mcp_call_items: vec![pending()],
            follow_up: None,
            failure: None,
        })
        .await
        .expect("the round ends");
    assert_eq!(built.round.output_index_offset, 5_i64);
}

fn offset_advance() -> SuppliedToolRound {
    SuppliedToolRound {
        results: vec![result("call_1")],
        pending_mcp_call_items: vec![pending()],
        follow_up: Some(Box::new(ScriptedEvents::new(vec![
            lifecycle("response.created", "resp_follow", Vec::new()),
            lifecycle("response.in_progress", "resp_follow", Vec::new()),
            added(0, message("msg_2")),
            event(&object(vec![
                ("type", text("response.custom.event")),
                ("output_index", text("4")),
            ])),
            lifecycle("response.completed", "resp_follow", vec![message("msg_2")]),
        ]))),
        failure: None,
    }
}

async fn assert_follow_up_frames(built: &mut Built, resumed: RoundStep) {
    let RoundStep::Emit(RoundEvent::Base(shifted)) = resumed else {
        panic!("the follow-up added event");
    };
    assert_eq!(field(&shifted, "output_index"), Some(number(3)));
    let custom_step = built.round.next_step().await.expect("the custom event");
    let RoundStep::Emit(RoundEvent::Base(custom_event)) = custom_step else {
        panic!("the custom event");
    };
    assert_eq!(field(&custom_event, "output_index"), Some(text("4")));
    let final_step = built.round.next_step().await.expect("the final completion");
    let RoundStep::Emit(RoundEvent::Base(final_event)) = final_step else {
        panic!("the merged completion");
    };
    assert_eq!(
        output_types(&final_event),
        vec![
            String::from("message"),
            String::from("mcp_call"),
            String::from("message"),
        ]
    );
}
