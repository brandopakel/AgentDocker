use super::*;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    agent: AgentRecord,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("checkout");
        std::fs::create_dir_all(root.join("d")).unwrap();
        for name in ["a.rs", "file name", "pattern", "2", "../elsewhere"] {
            std::fs::write(root.join(name), "original").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("../elsewhere", root.join("outside")).unwrap();
        let mut agent = bridge_record();
        agent.project = Some(agentdocker_core::ProjectRef::directory(&root));
        Self {
            _dir: dir,
            root,
            agent,
        }
    }

    fn bash(&self, command: &str) -> Input {
        Input {
            cwd: self.root.clone(),
            tool_name: Some("Bash".into()),
            tool_input: Some(json!({"command":command})),
            ..input("PreToolUse")
        }
    }

    async fn still_stale(&self, event: Input) {
        let file = self.root.join("a.rs");
        let backend = Mock::with(vec![Response::Stale {
            stale: vec![agentdocker_core::StalePath {
                path: file.clone(),
                observed: "was".into(),
                current: Some("now".into()),
                reason: "peer changed it".into(),
            }],
        }]);
        file_access(&backend, &event, &self.agent, &[])
            .await
            .unwrap();
        assert!(
            backend.requests().is_empty(),
            "unexpected observation for {:?}",
            event.tool_input
        );
        let patch = Input {
            cwd: self.root.clone(),
            ..bridge_patch("apply_patch")
        };
        let denied = file_access(&backend, &patch, &self.agent, &codex_write_paths(&patch))
            .await
            .unwrap()
            .unwrap();
        assert!(
            denied["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("peer changed it")
        );
        assert!(
            matches!(backend.requests().as_slice(), [Request::Stale { paths, .. }] if paths == &[file.to_string_lossy()])
        );
    }
}

#[tokio::test]
async fn at_most_sixteen_distinct_paths_per_event_and_no_partial_invocation() {
    let f = Fixture::new();
    let files: Vec<_> = (0..17).map(|n| format!("fixture-{n}")).collect();
    for name in &files {
        std::fs::write(f.root.join(name), "fixture").unwrap();
    }
    f.still_stale(f.bash(&format!("cat {}", files.join(" "))))
        .await;
    let backend = Mock::default();
    file_access(
        &backend,
        &f.bash(&format!(
            "cat {} fixture-0; cat fixture-16",
            files[..16].join(" ")
        )),
        &f.agent,
        &[],
    )
    .await
    .unwrap();
    assert!(
        matches!(backend.requests().as_slice(),[Request::Observe{paths,..}] if paths.len()==16)
    );
}

#[tokio::test]
async fn a_mention_or_uncertain_read_cannot_clear_a_stale_mark() {
    let f = Fixture::new();
    for command in [
        "echo a.rs",
        "git status -- a.rs",
        "false && cat a.rs",
        "true || cat a.rs",
        "false &&\ncat a.rs",
        "cat a.rs | wc -l",
        "cat a.rs | cut -c 0",
        "cat a.rs | cut -s -f1",
        "cat a.rs | sort",
        "cat a.rs | head -n 2 pattern",
        "cat a.rs > /dev/null",
        "cat a.rs | head > out",
        "cd d; cat a.rs",
        "command cd d; cat a.rs",
        "command -v a.rs",
        "for i in d; do cd d; done; cat a.rs",
        "PATH=bin; cat a.rs",
        "X=$(pwd); cat a.rs",
        "set -e; cat a.rs",
        "function read() { cd d; }; cat a.rs",
        "sed -i 's/a/b/' a.rs",
        "sed -n '1p;w o' a.rs",
        "sed -f a.rs",
        "tail -f a.rs",
        "rg -l x a.rs",
        "rg -c x a.rs",
        "rg -f a.rs",
        "rg --files a.rs",
        "rg a.rs d",
        "grep -q x a.rs",
        "rg --unknown x a.rs",
        "bash -c 'cat a.rs'",
        "bash -lc 'bash -lc \"cat a.rs\"'",
        "cat $V a.rs",
        "cat *.rs a.rs",
        "cat a.rs missing",
        "cat outside",
        "cat ../elsewhere",
        "cat <(cat a.rs)",
        "echo $(cat a.rs)",
        "echo 'x;cat a.rs'",
        "cat <<'DOC'\ncat a.rs\nDOC",
        "# ignored; cat a.rs",
        "cat a.rs &",
        "cat a.rs |",
        "cat 'a.rs",
        "(cat a.rs)",
    ] {
        f.still_stale(f.bash(command)).await;
    }
    for event in [
        Input {
            agent_id: Some("child".into()),
            ..f.bash("cat a.rs")
        },
        Input {
            tool_target_is_remote: Some(true),
            ..f.bash("cat a.rs")
        },
        Input {
            review_only: Some(true),
            ..f.bash("cat a.rs")
        },
        Input {
            hook_event_name: "PostToolUse".into(),
            tool_response: Some(json!("ok")),
            ..f.bash("cat a.rs")
        },
        Input {
            hook_event_name: "PostToolUse".into(),
            ..bridge_patch("apply_patch")
        },
        Input {
            hook_event_name: "PostToolUse".into(),
            tool_response: Some(json!({"error":"failed"})),
            ..bridge_patch("apply_patch")
        },
    ] {
        f.still_stale(event).await;
    }
}

#[tokio::test]
async fn only_literal_display_operands_are_observed_before_the_tool_runs() {
    let f = Fixture::new();
    for command in [
        "cat -n a.rs 2>/dev/null",
        "cat a.rs 2>&1",
        "nl -ba a.rs",
        "head -n 2 a.rs",
        "tail -2 a.rs",
        "head -c 2 a.rs",
        "sed -n '1,2p; $p' a.rs",
        "sed -n '1,$p' a.rs",
        "rg -n pattern a.rs",
        "rg -C 2 -e pattern a.rs d",
        "grep --regexp pattern a.rs",
        "grep -E 'x|y' a.rs",
        "nl a.rs | sed -n 1,2p | cut -c1-80",
        "cat a.rs|cut -f 1,3- -d :",
        "cat a.rs|cut -b -2",
        "bash -lc 'cat a.rs'",
        "cat a.rs || true",
        "cat a.rs && cat pattern",
        "rg x d/*.rs; cat a.rs",
        "command -v rg || true; cat a.rs",
        "echo $(pwd); cat a.rs",
        "echo $V\ncat a.rs",
        "cat <<'DOC'\ncat pattern\nDOC\ncat a.rs",
    ] {
        let backend = Mock::default();
        file_access(&backend, &f.bash(command), &f.agent, &[])
            .await
            .unwrap();
        assert!(
            matches!(backend.requests().as_slice(), [Request::Observe { agent,paths }] if agent == f.agent.id.as_str() && paths == &[f.root.join("a.rs").to_string_lossy()]),
            "{command}: {:?}",
            backend.requests()
        );
    }
    let backend = Mock::default();
    let image = Input {
        tool_name: Some("view_image".into()),
        tool_input: Some(json!({"path":"file name"})),
        ..f.bash("")
    };
    file_access(&backend, &image, &f.agent, &[]).await.unwrap();
    file_access(
        &backend,
        &f.bash("cat a.rs; head 'file name' ./a.rs"),
        &f.agent,
        &[],
    )
    .await
    .unwrap();
    assert!(
        matches!(backend.requests().as_slice(), [Request::Observe{paths:a,..}, Request::Observe{paths:b,..}]
        if a==&[f.root.join("file name").to_string_lossy()] && b.len()==2 && b[1]==a[0])
    );
}

#[tokio::test]
async fn a_move_checks_both_ends_even_when_the_destination_is_missing() {
    let f = Fixture::new();
    let event = Input {
        tool_name: Some("apply_patch".into()),
        tool_input: Some(
            json!({"command":"*** Begin Patch\n*** Update File: a.rs\n*** Move to: new.rs\n@@\n-a\n+b\n*** End Patch"}),
        ),
        ..f.bash("")
    };
    let backend = Mock::default();
    file_access(&backend, &event, &f.agent, &codex_write_paths(&event))
        .await
        .unwrap();
    let post = Input {
        hook_event_name: "PostToolUse".into(),
        tool_response: Some(json!("done")),
        ..event
    };
    file_access(&backend, &post, &f.agent, &[]).await.unwrap();
    assert!(matches!(backend.requests().as_slice(),[
        Request::Stale { paths:a,.. }, Request::Claim{..}, Request::Stale { paths:b,.. }, Request::Claim{..},
        Request::Observe{paths,..}
    ] if paths.len()==2 && paths.contains(&a[0]) && paths.contains(&b[0]) && paths.iter().any(|p| p.ends_with("/new.rs"))));
}
