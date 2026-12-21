use std::fmt::Write;

use crate::matara::Assignment;

pub const TOOLS_SERVER: &str = "matara";

pub const RESUME_INTERRUPTED: &str = "The runner restarted before it recorded the end of your last turn. Check the current Work Item and inbox, then continue from where you stopped. Do not repeat actions already done.";

pub fn system(a: &Assignment) -> String {
    let st = &a.station;
    let mut s = format!("You are the Station Worker of the Station {}", st.name);
    if let Some(t) = st.title.as_deref().filter(|t| !t.is_empty()) {
        let _ = write!(s, " ({t})");
    }
    s.push_str(" on a Matara Floor.");
    if let Some(j) = st.job.as_deref().filter(|j| !j.is_empty()) {
        let _ = write!(s, "\nYour job: {j}");
    }
    let _ = write!(
        s,
        "\n\nYou supply one Work Item. The first message is its request. Work through the work item tools of the MCP server \"{TOOLS_SERVER}\": work_item reads your item, create_work_item sends work to a Station you send to, inbox shows what has arrived, and return_result hands your result to your Customer. When you have created items and are waiting for their results, end your turn: you get a new message when something arrives in your inbox. When you are done, call return_result and end your turn."
    );
    s.push_str(
        "\n\nAn Ask can be a question or a direction and stays open until it is answered. \
         Use ask to send an Ask and answer to reply to one.",
    );
    s.push_str("\n\nHandoff comes first. Before you work on your item, review it: find what is ambiguous and what you would push back on. Then commit to it with commit_work_item, stating your understanding of it, or push back with push_back, giving your reasons. Your Customer replies by amending the item or keeping it as it is, and you review it again. After the item's rounds of push back you can no longer push back: disagree and commit. Do not do the work during handoff; light work to learn what committing takes is fine. Once you commit, your item is in work: go on in the same turn and do the work. No message tells you to start. Your Customer may amend the item later, which sends it back to handoff with fresh rounds of push back. For an item you create you are its Customer: reply to its supplier's push back with amend_work_item.");
    if a.destinations.is_empty() {
        s.push_str("\n\nYou send to no Stations.");
    } else {
        s.push_str("\n\nStations you send to:");
        for t in &a.destinations {
            let _ = write!(s, "\n- {}", t.name);
            if let Some(title) = t.title.as_deref().filter(|x| !x.is_empty()) {
                let _ = write!(s, " ({title})");
            }
            if let Some(j) = t.job.as_deref().filter(|x| !x.is_empty()) {
                let _ = write!(s, ": {j}");
            }
            for p in &t.profiles {
                let _ = write!(
                    s,
                    "\n  - profile {}{}: {} {}",
                    p.name,
                    if p.recommended { " (recommended)" } else { "" },
                    p.harness,
                    p.model
                );
                if let Some(e) = &p.effort {
                    let _ = write!(s, " effort {e}");
                }
                if let Some(w) = p.when.as_deref().filter(|x| !x.is_empty()) {
                    let _ = write!(s, "; when: {w}");
                }
                if let Some(c) = p.cost_hint.as_deref().filter(|x| !x.is_empty()) {
                    let _ = write!(s, "; cost: {c}");
                }
            }
        }
    }
    if let Some(p) = st.prompt.as_deref().filter(|p| !p.trim().is_empty()) {
        let _ = write!(s, "\n\nYour Station's prompt:\n{p}");
    }
    s
}

/// The item's inputs for the Station, led by a blank line; empty when it has none.
pub fn inputs(a: &Assignment) -> String {
    if a.item.attachments.is_empty() {
        return String::new();
    }
    let mut s = String::from("\n\nInputs attached to this item:");
    for x in &a.item.attachments {
        match (&x.file_sha256, &x.path, &x.url) {
            (Some(sha), path, _) => {
                let _ = write!(
                    s,
                    "\n- {} (sha256 {sha}): {}",
                    x.label,
                    path.as_deref().unwrap_or_default()
                );
            }
            (None, _, url) => {
                let _ = write!(s, "\n- {}: {}", x.label, url.as_deref().unwrap_or_default());
            }
        }
    }
    s.push_str("\nA Station further down sees an input only if you attach the same File to the child item you create, so pass inputs on by intent: attach to each child the inputs it needs, and no others, with the `attachments` argument of `create_work_item`: a File input by its `file_sha256` (the sha256 shown above), a link by its `url`.");
    s
}

/// The first turn of an item that is not in handoff: its request, then its inputs.
pub fn first_turn(a: &Assignment) -> String {
    format!("{}{}", a.item.request, inputs(a))
}

pub fn handoff(a: &Assignment) -> String {
    let rounds = match a.rounds_left() {
        0 => "You have no rounds of push back left: commit to it.".to_owned(),
        1 => "You have 1 round of push back.".to_owned(),
        n => format!("You have {n} rounds of push back."),
    };
    format!(
        "You have a new work item in handoff: {}.\nTitle: {}\n\nRequest:\n{}\n\nAcceptance check (your Customer will judge your result against this):\n{}{}\n\nReview it, then commit to it with commit_work_item, stating your understanding, or push back with push_back, giving your reasons. {rounds} Do not do the work before you commit; you may make Asks and create work items to learn what committing takes. Once you have committed, the item is in work: do the work in the same turn.",
        a.item.id,
        a.item.title,
        a.item.request,
        a.item
            .acceptance
            .as_deref()
            .filter(|x| !x.trim().is_empty())
            .unwrap_or("(none given)"),
        inputs(a)
    )
}

pub fn load_skills(names: &[String]) -> String {
    format!(
        "You MUST load these skills now, before anything else: {}.",
        names.join(", ")
    )
}

/// The turn sent after one the harness failed part way, instead of the same prompt again.
pub fn continue_after(error: &str) -> String {
    format!(
        "Your last turn ended with an error: {error}. Continue from where you stopped; do not repeat actions already done."
    )
}

pub fn wake(pending: u64) -> String {
    format!(
        "Something new is in your inbox ({pending} pending). Call inbox to read it, then act on it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matara::{Attachment, Floor, Revision, Station, Target, TargetProfile, WorkItem};

    fn work_item() -> Assignment {
        Assignment {
            item: WorkItem {
                id: "w".into(),
                work_order_id: "o".into(),
                station_id: "s".into(),
                profile: None,
                title: "t".into(),
                request: "r".into(),
                attempt: 1,
                acceptance: None,
                state: "in_work".into(),
                push_back_count: 0,
                commitment: None,
                attachments: vec![],
            },
            revision: Revision {
                id: "rev".into(),
                number: 12,
                floor_id: "f".into(),
                handoff_rounds: 2,
            },
            floor: Floor {
                id: "f".into(),
                name: "Floor".into(),
            },
            station: Station {
                id: "s".into(),
                name: "alpha".into(),
                title: Some("Lead".into()),
                job: Some("Plans the work".into()),
                prompt: Some("Be brief.".into()),
                profiles: vec![],
                mcp_server_names: vec![],
                setup: None,
            },
            destinations: vec![Target {
                name: "beta".into(),
                title: None,
                job: Some("Does the work".into()),
                profiles: vec![TargetProfile {
                    name: "quick".into(),
                    harness: "claude-code".into(),
                    model: "m".into(),
                    effort: Some("low".into()),
                    when: Some("small tasks".into()),
                    cost_hint: Some("cheap".into()),
                    recommended: true,
                }],
            }],
        }
    }

    #[test]
    fn frames_the_station_and_ends_with_its_own_prompt() {
        let s = system(&work_item());
        assert!(s.starts_with("You are the Station Worker of the Station alpha (Lead)"));
        assert!(s.contains("Your job: Plans the work"));
        assert!(s.contains(
            "- beta: Does the work\n  - profile quick (recommended): claude-code m effort low; when: small tasks; cost: cheap"
        ));
        assert!(s.ends_with("Your Station's prompt:\nBe brief."));
        assert!(s.contains("Handoff comes first."));
        assert!(s.contains("Once you commit, your item is in work: go on in the same turn"));
        assert!(!s.contains("work slot"));
        assert!(
            s.split_whitespace().count() < 400,
            "{}",
            s.split_whitespace().count()
        );
    }

    #[test]
    fn station_prompts_explain_asks_and_their_use_during_handoff() {
        let a = work_item();
        let s = system(&a);
        assert!(s.contains("An Ask can be a question or a direction"));
        assert!(s.contains("stays open until it is answered"));
        assert!(s.contains("Use ask to send an Ask and answer to reply to one"));
        assert!(handoff(&a).contains("you may make Asks and create work items"));
    }

    #[test]
    fn hands_off_the_item_with_the_rounds_left() {
        let mut a = work_item();
        a.item.state = "in_handoff".into();
        a.item.acceptance = Some("It is planned".into());
        let h = handoff(&a);
        assert!(h.starts_with(
            "You have a new work item in handoff: w.\nTitle: t\n\nRequest:\nr\n\nAcceptance check"
        ));
        assert!(h.contains("It is planned"));
        assert!(h.contains("You have 2 rounds of push back."));
        assert!(h.contains("Do not do the work before you commit"));
        assert!(h.ends_with("the item is in work: do the work in the same turn."));
        a.item.push_back_count = 2;
        a.item.acceptance = None;
        let h = handoff(&a);
        assert!(h.contains("(none given)"));
        assert!(h.contains("no rounds of push back left"));
        assert!(!h.contains("Inputs attached"), "{h}");
        assert!(!h.contains("pass inputs on"), "{h}");
    }

    fn with_inputs() -> Assignment {
        let mut a = work_item();
        a.item.attachments = vec![
            Attachment {
                label: "Spec".into(),
                url: None,
                file_sha256: Some("abc".into()),
                path: Some("/home/matarunner/inputs/w/abc".into()),
            },
            Attachment {
                label: "Docs".into(),
                url: Some("https://example.com/docs".into()),
                file_sha256: None,
                path: None,
            },
        ];
        a
    }

    #[test]
    fn the_handoff_lists_the_inputs_and_says_to_pass_them_on_by_intent() {
        let mut a = with_inputs();
        a.item.state = "in_handoff".into();
        a.item.acceptance = Some("It is planned".into());
        let h = handoff(&a);
        assert!(
            h.contains(
                "It is planned\n\nInputs attached to this item:\n- Spec (sha256 abc): /home/matarunner/inputs/w/abc\n- Docs: https://example.com/docs\nA Station further down sees an input only if you attach the same File to the child item you create, so pass inputs on by intent: attach to each child the inputs it needs, and no others, with the `attachments` argument of `create_work_item`: a File input by its `file_sha256` (the sha256 shown above), a link by its `url`."
            ),
            "{h}"
        );
        assert!(
            h.find("Inputs attached").unwrap() < h.find("Review it").unwrap(),
            "inputs come before the instructions: {h}"
        );
        assert!(h.ends_with("the item is in work: do the work in the same turn."));
    }

    #[test]
    fn the_first_turn_is_the_request_and_then_the_inputs() {
        assert_eq!(first_turn(&work_item()), "r");
        let t = first_turn(&with_inputs());
        assert!(t.starts_with("r\n\nInputs attached to this item"), "{t}");
        assert!(t.contains("- Spec (sha256 abc): /home/matarunner/inputs/w/abc"));
        assert!(t.contains("- Docs: https://example.com/docs"));
        assert!(t.contains("attach the same File to the child item you create"));
    }
}
