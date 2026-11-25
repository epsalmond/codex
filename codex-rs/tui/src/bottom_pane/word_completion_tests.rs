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
fn learns_prompt_words_and_keeps_only_recent_prompts() {
    let mut completer = WordCompleter::default();
    assert_eq!(completer.predict("look up zephy"), None);
    assert_eq!(
        completer.predict("zephyrometer is the name. look up zephy"),
        Some("rometer".into())
    );
    completer.observe_prompt("Look up the zephyrometer manual and the résumé.");
    assert_eq!(completer.predict("check the zephy"), Some("rometer".into()));
    assert_eq!(
        completer.predict("please review my rés"),
        Some("umé".into())
    );

    for _ in 0..RECENT_PROMPT_LIMIT {
        completer.observe_prompt("Check the configuration file.");
    }
    assert_eq!(completer.predict("look up zephy"), None);
}

#[test]
fn skips_completed_ambiguous_and_nonprose_words() {
    let mut completer = WordCompleter::default();
    for draft in [
        "",
        "please ",
        "please ex",
        "please explain",
        "the",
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
        "~~~~\n~~~\ncheck the current con",
        "    check the current con",
    ] {
        assert_eq!(completer.predict(draft), None, "{draft:?}");
    }
    completer.observe_prompt("```\nzephyrometer\n```\n! echo zephyrometer");
    assert_eq!(completer.predict("check the zephy"), None);
    assert_eq!(
        completer.predict("read `source` and explain the diff"),
        Some("erence".into())
    );
}
