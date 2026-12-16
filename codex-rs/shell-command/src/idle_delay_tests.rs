use super::is_idle_shell_delay;

fn bash(script: &str) -> Vec<String> {
    vec![
        "/bin/bash".to_string(),
        "-lc".to_string(),
        script.to_string(),
    ]
}

fn pwsh(script: &str) -> Vec<String> {
    vec![
        "pwsh".to_string(),
        "-NoProfile".to_string(),
        "-Command".to_string(),
        script.to_string(),
    ]
}

#[test]
fn rejects_bare_sleep_and_trivial_acknowledgement_chains() {
    let rejected_bash = [
        "sleep 12",
        "sleep 12;",
        "  sleep   12  \n",
        "sleep 0.5",
        "sleep 12s",
        "sleep 2m",
        "sleep 1 2",
        "sleep -- 5",
        "/bin/sleep 12",
        "/usr/bin/sleep 12",
        "command sleep 12",
        "command -- sleep 12",
        "exec sleep 12",
        "sleep 12 && printf 'done\\n'",
        "sleep 12 && printf \"done\\n\"",
        "sleep 12 && printf $'done\\n'",
        "sleep 12; echo done",
        "sleep 12; echo done;",
        "sleep 12 && echo \"ready\";",
        "sleep 12 && true",
        "sleep 12; :",
        "sleep 5 && sleep 5",
        "echo waiting && sleep 12 && printf 'done\\n'",
        "sleep 12\nprintf 'done\\n'\n",
        "# wait for child\nsleep 12 && echo done",
        "sh -c 'sleep 12'",
        "sh -c \"sleep 12 && printf 'done\\n'\"",
        "bash -lc 'sleep 12; echo ok'",
        "bash -l -c 'sleep 12'",
        "zsh -c 'sleep 12 && true'",
    ];

    for script in rejected_bash {
        assert!(
            is_idle_shell_delay(&bash(script)),
            "expected idle shell delay to be rejected: {script:?}"
        );
    }

    let rejected_pwsh = [
        "Start-Sleep -Seconds 12",
        "start-sleep 12",
        "Start-Sleep -Milliseconds 5000",
        "Start-Sleep -Seconds 12; Write-Output done",
        "Start-Sleep -Seconds 12; echo done",
        "sleep 12",
        "powershell -Command 'Start-Sleep -Seconds 12'",
        "pwsh -NoProfile -Command \"Start-Sleep 5; Write-Host ok\"",
    ];

    for script in rejected_pwsh {
        assert!(
            is_idle_shell_delay(&pwsh(script)),
            "expected PowerShell idle delay to be rejected: {script:?}"
        );
    }

    assert!(is_idle_shell_delay(&[
        "sleep".to_string(),
        "12".to_string()
    ]));
}

#[test]
fn preserves_real_commands_mentions_redirections_and_retry_loops() {
    let allowed_bash = [
        "",
        "   ",
        "# just a comment",
        "rg sleep",
        "grep sleep src/lib.rs",
        "cargo test sleep",
        "echo \"sleep 12\"",
        "printf 'sleep 12\\n'",
        "true",
        ":",
        "sleep --help",
        "sleep --version",
        "command -v sleep",
        "sleep 1 && curl http://localhost:8080/health",
        "start-server && sleep 1 && curl http://localhost:8080/health",
        "sleep 1; git status",
        "sleep 1 && ls -la",
        "sleep 1; printf late > marker",
        "sleep 1 && echo \"$(date)\"",
        "sleep 1 | cat",
        "sleep 1 || echo failed",
        "sleep 1 &",
        "sleep 2; echo terminal-tail; exit 0",
        "for i in {1..300}; do if test -f async-release; then echo terminal-tail; exit 0; fi; sleep 0.05; done; exit 9",
        "while [ ! -f ready ]; do sleep 0.05; done; echo done",
        "wait-for-status pr 123",
        "./scripts/wait-for-build -- cargo test",
        "sh -c 'sleep 1 && curl http://localhost:8080/health'",
        "bash -lc 'echo sleep 12'",
        "sleep 1 && printf -v out done",
    ];

    for script in allowed_bash {
        assert!(
            !is_idle_shell_delay(&bash(script)),
            "expected real command to be preserved: {script:?}"
        );
    }

    let allowed_pwsh = [
        "Write-Output 'Start-Sleep -Seconds 12'",
        "Get-Content sleep.log",
        "for ($i=0; $i -lt 300; $i++) { if (Test-Path async-release) { echo terminal-tail; exit 0 }; Start-Sleep -Milliseconds 50 }; exit 9",
        "Start-Sleep -Seconds 1; Get-Process",
        "Start-Sleep -Seconds 1; echo terminal-tail; exit 0",
    ];

    for script in allowed_pwsh {
        assert!(
            !is_idle_shell_delay(&pwsh(script)),
            "expected PowerShell real command to be preserved: {script:?}"
        );
    }
}
