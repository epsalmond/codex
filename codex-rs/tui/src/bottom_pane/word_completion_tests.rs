use super::*;

#[test]
fn completes_a_word_in_a_fresh_composer() {
    let completer = WordCompleter::default();
    assert_eq!(
        completer.predict("please explain the diff"),
        Some("erence".into())
    );
    assert_eq!(completer.predict("can you expla"), Some("in".into()));
    assert_eq!(completer.predict("can you Expla"), Some("in".into()));
    assert_eq!(completer.predict("can you EXPLA"), Some("IN".into()));
    assert_eq!(completer.predict("it was beauti"), Some("ful".into()));
    assert_eq!(completer.predict("i could not remem"), Some("ber".into()));
}

#[test]
fn completes_ordinary_prose_from_the_frequency_vocabulary() {
    let completer = WordCompleter::default();
    for (draft, suffix) in [
        ("We should sched", "ule"),
        ("I missed the appointm", "ent"),
        ("Let me know if that is acceptab", "le"),
        ("Please confirm your availabi", "lity"),
        ("This will proba", "bly"),
        ("The most impor", "tant"),
        ("They requested documentat", "ion"),
    ] {
        assert_eq!(
            completer.predict(draft).as_deref(),
            Some(suffix),
            "{draft:?}"
        );
    }
}

#[test]
fn completes_short_words_when_the_prefix_is_decisive() {
    let completer = WordCompleter::default();
    assert_eq!(completer.predict("can y"), Some("ou".into()));
    assert_eq!(completer.predict("can Y"), Some("ou".into()));
    assert_eq!(completer.predict("can yo"), Some("u".into()));
    assert_eq!(completer.predict("can you tell me a jok"), Some("e".into()));
    assert_eq!(completer.predict("that's funn"), Some("y".into()));
    for draft in ["can you", "tell me a jo", "tell me a joke", "that's fun"] {
        assert_eq!(completer.predict(draft), None, "{draft:?}");
    }
}

#[test]
fn uses_context_to_disambiguate_candidates() {
    let completer = WordCompleter::default();
    assert_eq!(
        completer.predict("close the active con"),
        Some("nection".into())
    );
    assert_eq!(
        completer.predict("check the current con"),
        Some("figuration".into())
    );
    assert_eq!(completer.predict("can you expl"), Some("ain".into()));
    assert_eq!(completer.predict("can you explai"), Some("n".into()));
}

#[test]
fn learns_an_uncommon_word_after_one_observation() {
    let mut completer = WordCompleter::default();
    assert_eq!(completer.predict("look up zephy"), None);
    assert_eq!(
        completer.predict("zephyrometer is the name. look up zephy"),
        Some("rometer".into())
    );
    for word in ["zephyrometer", "résumé", "Lasse", "Chaitanya"] {
        completer.observe_word(word);
    }
    assert_eq!(completer.predict("check the zephy"), Some("rometer".into()));
    assert_eq!(
        completer.predict("please review my rés"),
        Some("umé".into())
    );

    assert_eq!(completer.predict("Ask La"), Some("sse".into()));
    assert_eq!(completer.predict("Ask Las"), Some("se".into()));
    assert_eq!(completer.predict("Ask Ch"), Some("aitanya".into()));
    assert_eq!(completer.predict("Ask Chai"), Some("tanya".into()));
    assert_eq!(completer.predict("Ask Lasse"), None);
}

#[test]
fn drops_the_oldest_distinct_learned_words() {
    let mut completer = WordCompleter::default();
    completer.observe_word("zephyrometer");
    for first in 'a'..='z' {
        for second in 'a'..='z' {
            completer.observe_word(&format!("zyx{first}{second}"));
        }
    }
    assert_eq!(completer.learned.recent().count(), 512);
    assert_eq!(completer.predict("look up zephy"), None);
}

#[tokio::test]
async fn reloads_individual_words_with_original_capitalization() {
    let home = tempfile::tempdir().expect("temporary Codex home");
    let mut first = WordCompleter::default();
    let mut second = WordCompleter::default();
    first.configure(home.path(), HistoryPersistence::SaveAll);
    second.configure(home.path(), HistoryPersistence::SaveAll);
    first.observe_word("Lasse");
    second.observe_word("Chaitanya");
    tokio::join!(first.flush(), second.flush());

    let mut reloaded = WordCompleter::default();
    reloaded.configure(home.path(), HistoryPersistence::SaveAll);
    assert_eq!(reloaded.predict("Ask Las"), Some("se".into()));
    assert_eq!(reloaded.predict("Ask Chai"), Some("tanya".into()));
    let mut words = reloaded.learned.recent().collect::<Vec<_>>();
    words.sort_unstable();
    assert_eq!(words, ["Chaitanya", "Lasse"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let metadata = std::fs::metadata(home.path().join("word_completion_history.json"))
            .expect("word history exists");
        assert_eq!(metadata.permissions().mode() & 0o077, 0);
    }
}

#[tokio::test]
async fn disabled_history_keeps_observations_in_memory_only() {
    let home = tempfile::tempdir().expect("temporary Codex home");
    let mut completer = WordCompleter::default();
    completer.configure(home.path(), HistoryPersistence::SaveAll);
    completer.observe_word("Lasse");
    completer.flush().await;

    completer.configure(home.path(), HistoryPersistence::None);
    assert_eq!(completer.predict("Ask Las"), Some("t".into()));
    completer.observe_word("Chaitanya");
    assert_eq!(completer.predict("Ask Chai"), Some("tanya".into()));
    completer.flush().await;

    let mut reloaded = WordCompleter::default();
    reloaded.configure(home.path(), HistoryPersistence::SaveAll);
    assert_eq!(reloaded.learned.recent().collect::<Vec<_>>(), ["Lasse"]);
}

#[test]
fn skips_completed_ambiguous_and_nonprose_words() {
    let completer = WordCompleter::default();
    for draft in [
        "",
        "please ",
        "please pr",
        "please explain",
        "the",
        "we can schedule",
        "they made an appointment",
        "we should import",
        "comp",
        "! explain the diff",
        "/config diff",
        "check /tmp/conf",
        "check src\\conf",
        "check module.conf",
        "check file_conf",
        "check https://site/conf",
        "check `config diff",
        "check ``config ` diff",
        "```sh\ncheck the current con",
        "```sh\n> check\ncheck the current con",
        "> ```rust\n> please explain the diff",
        "- ~~~rust\n  please explain the diff",
        "in `a multi-line span\nplease explain the diff",
        "~~~~\n~~~\ncheck the current con",
        "    check the current con",
    ] {
        assert_eq!(completer.predict(draft), None, "{draft:?}");
    }
    assert_eq!(
        completer.predict("read `source` and explain the diff"),
        Some("erence".into())
    );
}

#[test]
fn only_identifies_finished_prose_tokens_for_learning() {
    assert_eq!(
        finished_prose_word("I spoke with Chaitanya"),
        Some("Chaitanya")
    );
    assert_eq!(finished_prose_word("Ask (Lasse"), Some("Lasse"));
    assert_eq!(
        finished_prose_word("After `code\nspan` ask Lasse"),
        Some("Lasse")
    );
    for draft in [
        "! echo zephyrometer",
        "/rename zephyrometer",
        "Read ./zephyrometer",
        "Read src\\zephyrometer",
        "export TOKEN=secretword",
        "Key ABCDEFGH",
        "Key x0zyx",
        "Key abcDefghijklmn",
        "The file `zephyrometer",
        "The path `a multi-line span\nzephyrometer",
        "```\nzephyrometer",
        "> ```python\n> zephyrometer",
        "- ~~~rust\n  Zornwind",
        "10. ~~~rust\n    Zornwind",
        "    zephyrometer",
    ] {
        assert_eq!(finished_prose_word(draft), None, "{draft:?}");
    }
}

#[test]
fn recognizes_prose_after_a_list_fence() {
    assert_eq!(
        finished_prose_word("- ~~~rust\n  Zornwind\n  ~~~\n  Ask Lasse"),
        Some("Lasse")
    );
    assert_eq!(
        finished_prose_word("- ~~~rust\n  Zornwind\n\nAsk Chaitanya"),
        Some("Chaitanya")
    );
}
