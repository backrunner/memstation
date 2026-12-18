use super::*;

#[test]
fn keeping_reports_through_growth_must_not_buy_a_new_charge_from_the_difference() {
    let mut input = query();
    input.top_n = 8;
    input.query = "How many rowing practices did I finish last month?".into();
    let day = NaiveDate::from_ymd_opt(2026, 5, 20).unwrap();
    let first = "I joined a rowing race.";
    let second = "I completed a rowing clinic.";
    let charge = "I paid $39 for tea.";
    let mut observed = 0;
    let mut recovered = 0;
    let mut leaks = Vec::new();
    for count in [1, 5, 14] {
        let mut docs = Vec::new();
        for n in 0..count + 12 {
            let mut d = exchange(1);
            d.generation_id = "g".into();
            d.conversation_id = format!("topic-{n}");
            d.id = format!("record-{n}");
            d.node_id = format!("node:{n}");
            let message = match n {
                0 => first.to_owned(),
                n if n == count + 11 => second.to_owned(),
                n if n == count + 10 => charge.to_owned(),
                n if n <= count => format!(
                    "Can you check last month's rowing practices in notice {n} and compare all the schedules for us before next weekend?"
                ),
                _ => format!(
                    "I received the activity report {n} last month. There was a poster for each of the classes in the lobby."
                ),
            };
            let user = format!("user: {message}");
            d.content = format!("{user}\nassistant: Noted.");
            d.metadata.get_mut("user_turn_spans").unwrap()[0]["end"] = json!(user.len());
            d.metadata.insert(
                "content_hash".into(),
                json!(hex::encode(Sha256::digest(&d.content))),
            );
            d.metadata
                .insert("source_conversation_revision".into(), json!(7));
            d.metadata
                .insert("message_times".into(), json!({"1":"2026-04-08T09:41:00Z"}));
            docs.push(d);
        }
        let mut control = docs.clone();
        control
            .last_mut()
            .unwrap()
            .metadata
            .remove("source_conversation_revision");
        for evidence in [true, false] {
            let source = Context {
                pool: ExcerptPool::new(&input, day, &control, control.len()),
                evidence,
            };
            let candidate = Context {
                pool: ExcerptPool::new(&input, day, &docs, docs.len()),
                evidence,
            };
            for size in (238..960).step_by(7) {
                let render = |c: &Context<'_>| {
                    c.render(
                        Vec::new(),
                        String::new(),
                        size,
                        QuotePlan::Expand(&Selection::default()),
                    )
                };
                let trial = render(&candidate);
                if trial.quotes.expansion_base().is_none() {
                    continue;
                }
                observed += 1;
                if count == 1
                    || !trial.text.contains(second)
                    || !trial.text.contains("Can you check")
                {
                    leaks.push((count, evidence, size, 0));
                }
                for delta in [1, 2, 9, 27, 53, 224, 1800] {
                    let mut base = render(&source);
                    let mut upgraded = render(&candidate);
                    let space = size + delta;
                    source.try_expand(&mut base, &[], &[], space, space);
                    candidate.try_expand(&mut upgraded, &[], &[], space, space);
                    if !upgraded.text.contains(first)
                        || !upgraded.text.contains(second)
                        || (upgraded.text.contains(charge) && !base.text.contains(charge))
                        || estimate_evidence_tokens(&upgraded.text) > space
                    {
                        leaks.push((count, evidence, size, delta));
                    }
                    if upgraded.text.contains("Can you check")
                        && upgraded.text.contains(second)
                        && upgraded.text.contains(charge)
                        && upgraded.text == base.text
                    {
                        recovered += 1;
                    }
                }
            }
        }
    }
    assert!(
        leaks.is_empty(),
        "{} {:?}",
        leaks.len(),
        &leaks[..leaks.len().min(20)]
    );
    assert!(observed > 0 && recovered > 0, "{observed} {recovered}");
}
