//! The interface's types, and a fake provider that shows the trait can be
//! implemented and called from a spawned task (the compile-time test).

use super::*;

fn rev(id: &str) -> RevisionId {
    RevisionId::new(id).unwrap()
}

#[test]
fn a_revision_id_is_kept_as_given() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let id = rev(sha);
    assert_eq!(id.as_str(), sha);
    assert_eq!(id.to_string(), sha);
    assert_eq!(id, rev(sha));
    assert!(RevisionId::new("x".repeat(MAX_REVISION_BYTES)).is_ok());
}

#[test]
fn a_revision_id_that_could_be_misread_is_refused() {
    let long = "x".repeat(MAX_REVISION_BYTES + 1);
    for bad in ["", "-x", "a b", "a\nb", "a\tb", "a\0b", long.as_str()] {
        let why = RevisionId::new(bad).unwrap_err();
        assert_eq!(why.kind, ErrorKind::Invalid, "{bad:?}");
    }
}

#[test]
fn a_changed_file_lists_both_paths_of_a_rename() {
    let file = ChangedFile::new(
        "src/new.rs",
        FileStatus::Renamed {
            from: "src/old.rs".into(),
        },
    )
    .unwrap();
    assert_eq!(file.paths(), ["src/new.rs", "src/old.rs"]);
    let copied = ChangedFile::new("b", FileStatus::Copied { from: "a".into() }).unwrap();
    assert_eq!(copied.paths(), ["b", "a"]);
    let plain = ChangedFile::new("README.md", FileStatus::Modified).unwrap();
    assert_eq!(plain.paths(), ["README.md"]);
}

#[test]
fn a_changed_file_outside_the_working_copy_is_refused() {
    for bad in ["", "/etc/passwd", "\\x", "C:/x", "c:x", "a\0b"] {
        let why = ChangedFile::new(bad, FileStatus::Added).unwrap_err();
        assert_eq!(why.kind, ErrorKind::Invalid, "{bad:?}");
    }
    let why = ChangedFile::new(
        "ok",
        FileStatus::Renamed {
            from: "/abs".into(),
        },
    )
    .unwrap_err();
    assert_eq!(why.kind, ErrorKind::Invalid);
}

#[test]
fn a_conflict_sorts_its_files_and_needs_one() {
    let conflict = Conflict::new(
        ConflictKind::Rename,
        vec!["b.rs".into(), "a.rs".into(), "b.rs".into()],
    )
    .unwrap();
    assert_eq!(conflict.files, ["a.rs", "b.rs"]);
    assert_eq!(conflict.kind, ConflictKind::Rename);
    let none = Conflict::new(ConflictKind::Content, Vec::new()).unwrap_err();
    assert_eq!(none.kind, ErrorKind::Invalid);
    let outside = Conflict::new(ConflictKind::Content, vec!["/x".into()]).unwrap_err();
    assert_eq!(outside.kind, ErrorKind::Invalid);
}

#[test]
fn only_timeouts_and_unreachable_remotes_are_worth_retrying() {
    let retry = [ErrorKind::Timeout, ErrorKind::Unavailable];
    for kind in [
        ErrorKind::Missing,
        ErrorKind::Timeout,
        ErrorKind::Invalid,
        ErrorKind::NotFound,
        ErrorKind::Refused,
        ErrorKind::Stale,
        ErrorKind::Unavailable,
        ErrorKind::Failed,
        ErrorKind::Unsupported,
    ] {
        let error = ProviderError::new(kind, "said");
        assert_eq!(error.is_retryable(), retry.contains(&kind), "{kind:?}");
        assert_eq!(error.to_string(), "said");
    }
    let boxed: Box<dyn std::error::Error + Send + Sync> =
        Box::new(ProviderError::new(ErrorKind::Failed, "x"));
    assert_eq!(boxed.to_string(), "x");
}

#[test]
fn changes_count_moved_ahead_and_unrecorded_work() {
    let clean = Changes {
        head: rev("a"),
        ahead: 0,
        moved: false,
        subject: None,
        recorded: Vec::new(),
        unlisted: false,
        unrecorded: Vec::new(),
    };
    assert!(!clean.has_changes());
    let untracked = Changes {
        unrecorded: vec![ChangedFile::new("new.txt", FileStatus::Untracked).unwrap()],
        ..clean.clone()
    };
    assert!(untracked.has_changes());
    assert!(
        Changes {
            moved: true,
            ..clean.clone()
        }
        .has_changes()
    );
    assert!(Changes { ahead: 1, ..clean }.has_changes());
}

/// A provider that holds one working copy in memory; enough to call every
/// method through the trait.
struct Fake {
    base: RevisionId,
}

impl Provider for Fake {
    async fn check_repository(&self, repo: &str, _: Duration) -> Result<PathBuf, ProviderError> {
        Ok(PathBuf::from(repo))
    }

    async fn check_base(&self, _: &Path, name: &str, _: Duration) -> Result<(), ProviderError> {
        if name == "main" {
            Ok(())
        } else {
            Err(ProviderError::new(ErrorKind::NotFound, "no such line"))
        }
    }

    async fn prepare(
        &self,
        request: &PrepareRequest,
        _: Duration,
    ) -> Result<Prepared, ProviderError> {
        Ok(Prepared {
            base_name: request.base.clone().unwrap_or_else(|| "main".into()),
            base: self.base.clone(),
        })
    }

    async fn changes(
        &self,
        _: &Path,
        base: &RevisionId,
        _: Duration,
    ) -> Result<Changes, ProviderError> {
        Ok(Changes {
            head: base.clone(),
            ahead: 0,
            moved: false,
            subject: None,
            recorded: Vec::new(),
            unlisted: false,
            unrecorded: Vec::new(),
        })
    }

    async fn diff(
        &self,
        _: &Path,
        _: &RevisionId,
        _: &RevisionId,
        _: usize,
        _: Duration,
    ) -> Result<Diff, ProviderError> {
        Ok(Diff {
            files: Vec::new(),
            counts: Vec::new(),
            patch: String::new(),
            truncated: false,
        })
    }

    async fn fetch(
        &self,
        _: &Source,
        _: Option<&RevisionId>,
        _: Duration,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn publish(
        &self,
        _: &Path,
        _: &str,
        revision: &RevisionId,
        _: Duration,
    ) -> Result<RevisionId, ProviderError> {
        Ok(revision.clone())
    }

    async fn update(
        &self,
        _: &Path,
        base: &RevisionId,
        _: Duration,
    ) -> Result<Integration, ProviderError> {
        Ok(Integration::Integrated(base.clone()))
    }

    async fn tip(&self, _: &Path, _: &str, _: Duration) -> Result<RevisionId, ProviderError> {
        Ok(self.base.clone())
    }

    async fn integrate(
        &self,
        _: &Path,
        _: &str,
        expected: &RevisionId,
        revision: &RevisionId,
        _: Duration,
    ) -> Result<Integration, ProviderError> {
        if expected != &self.base {
            return Err(ProviderError::new(ErrorKind::Stale, "the target moved"));
        }
        Ok(Integration::Integrated(revision.clone()))
    }

    async fn conflicts(
        &self,
        _: &Path,
        _: &RevisionId,
        _: &RevisionId,
        _: Duration,
    ) -> Result<Vec<Conflict>, ProviderError> {
        Ok(vec![Conflict::new(
            ConflictKind::Content,
            vec!["a.rs".into()],
        )?])
    }

    async fn release(
        &self,
        _: &Source,
        _: &Path,
        _: &str,
        _: &RevisionId,
        _: Duration,
    ) -> Result<(), ProviderError> {
        Ok(())
    }
}

/// Generic over the trait the way a caller will be, run on a spawned task so
/// the futures must be `Send`.
async fn walk<P: Provider + 'static>(provider: std::sync::Arc<P>) -> Result<(), ProviderError> {
    let limit = Duration::from_secs(1);
    let copy = PathBuf::from("copy");
    let source = Source::Local {
        repo: PathBuf::from("repo"),
    };
    let request = PrepareRequest {
        source: source.clone(),
        path: copy.clone(),
        branch: "aurora/TRK-1-run1".into(),
        base: None,
    };
    let top = provider.check_repository("repo", limit).await?;
    provider.check_base(&top, "main", limit).await?;
    let made = provider.prepare(&request, limit).await?;
    // Safe to repeat: the same request gives the same answer.
    assert_eq!(provider.prepare(&request, limit).await?, made);
    assert_eq!(made.base_name, "main");
    let found = provider.changes(&copy, &made.base, limit).await?;
    assert!(!found.has_changes());
    provider
        .diff(&copy, &made.base, &found.head, 1024, limit)
        .await?;
    provider.fetch(&source, Some(&made.base), limit).await?;
    let sent = provider
        .publish(&copy, &request.branch, &found.head, limit)
        .await?;
    assert_eq!(sent, found.head);
    provider.update(&copy, &made.base, limit).await?;
    assert_eq!(provider.tip(&top, "main", limit).await?, made.base);
    let joined = provider
        .integrate(&top, "main", &made.base, &found.head, limit)
        .await?;
    assert_eq!(joined, Integration::Integrated(found.head.clone()));
    let stale = provider
        .integrate(&top, "main", &RevisionId::new("other")?, &found.head, limit)
        .await
        .unwrap_err();
    assert_eq!(stale.kind, ErrorKind::Stale);
    assert_eq!(
        provider
            .conflicts(&top, &made.base, &found.head, limit)
            .await?[0]
            .files,
        ["a.rs"]
    );
    provider
        .release(&source, &copy, &request.branch, &made.base, limit)
        .await?;
    provider
        .release(&source, &copy, &request.branch, &made.base, limit)
        .await
}

#[tokio::test]
async fn the_interface_can_be_implemented_and_called_from_any_task() {
    let fake = std::sync::Arc::new(Fake { base: rev("base") });
    tokio::spawn(walk(fake)).await.unwrap().unwrap();
}
