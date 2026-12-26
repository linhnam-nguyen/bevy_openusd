use std::collections::HashSet;

use gix::actor::Signature;
use gix::date::Time;
use gix::objs::{Commit, Kind, Tag, Tree, tree};
use gix::refs::transaction::PreviousValue;
use tempfile::tempdir;
use usd_git::{Error, GitRepository, Repository, RevisionId, TagInfo};

fn make_signature(time_seconds: i64) -> Signature {
    Signature {
        name: "USDHub Test".into(),
        email: "test@usdhub.invalid".into(),
        time: Time::new(time_seconds, 0),
    }
}

fn write_commit(
    repo: &gix::Repository,
    filename: &str,
    content: &[u8],
    parents: &[gix::ObjectId],
    message: &str,
    time_seconds: i64,
) -> gix::ObjectId {
    let blob_id = repo.write_blob(content).expect("write blob").detach();
    let tree_obj = Tree {
        entries: vec![tree::Entry {
            mode: tree::EntryKind::Blob.into(),
            filename: filename.into(),
            oid: blob_id,
        }],
    };
    let tree_id = repo.write_object(&tree_obj).expect("write tree").detach();
    let signature = make_signature(time_seconds);
    let commit = Commit {
        tree: tree_id,
        parents: parents.iter().copied().collect(),
        author: signature.clone(),
        committer: signature,
        encoding: None,
        message: message.into(),
        extra_headers: Vec::new(),
    };
    repo.write_object(&commit).expect("write commit").detach()
}

fn update_ref(repo: &gix::Repository, name: &str, target: gix::ObjectId) {
    repo.reference(name, target, PreviousValue::Any, "test fixture ref")
        .expect("update ref");
}

#[test]
fn dag_history_traverses_divergent_branches_and_merge_parents_deterministically() {
    let dir = tempdir().expect("create tempdir");
    let raw = gix::init(dir.path()).expect("init repository");

    // Build DAG:
    //   c1 (t=100)
    //   ├── c2 (t=200) on main
    //   │   └── c4 (t=400) merge(c2, c3) on main
    //   └── c3 (t=300) on feature/wing
    //       └── c5 (t=500) on feature/unmerged
    let c1 = write_commit(
        &raw,
        "scene.usda",
        b"#usda 1.0\n# c1\n",
        &[],
        "root commit",
        100,
    );
    let c2 = write_commit(
        &raw,
        "scene.usda",
        b"#usda 1.0\n# c2\n",
        &[c1],
        "main step",
        200,
    );
    let c3 = write_commit(
        &raw,
        "scene.usda",
        b"#usda 1.0\n# c3\n",
        &[c1],
        "feature step",
        300,
    );
    let c4 = write_commit(
        &raw,
        "scene.usda",
        b"#usda 1.0\n# c4\n",
        &[c2, c3],
        "merge feature into main",
        400,
    );
    let c5 = write_commit(
        &raw,
        "scene.usda",
        b"#usda 1.0\n# c5\n",
        &[c3],
        "unmerged branch tip",
        500,
    );

    update_ref(&raw, "refs/heads/main", c4);
    update_ref(&raw, "refs/heads/feature/unmerged", c5);

    let repository = Repository::open(dir.path()).expect("open repository");
    let tips = vec![
        RevisionId::new(c4.to_string()),
        RevisionId::new(c5.to_string()),
        RevisionId::new(c4.to_string()), // duplicate tip must be deduplicated
    ];

    let full = repository
        .dag_history_page(&tips, None, 10)
        .expect("walk full multi-tip DAG");
    assert!(!full.has_more);
    assert!(full.next_cursor.is_none());
    assert_eq!(full.total_loaded, 5);

    let expected_order = vec![
        RevisionId::new(c5.to_string()),
        RevisionId::new(c4.to_string()),
        RevisionId::new(c3.to_string()),
        RevisionId::new(c2.to_string()),
        RevisionId::new(c1.to_string()),
    ];
    let actual_order: Vec<RevisionId> = full.commits.iter().map(|c| c.id.clone()).collect();
    assert_eq!(actual_order, expected_order);

    let merge_commit = full
        .commits
        .iter()
        .find(|commit| commit.id == RevisionId::new(c4.to_string()))
        .expect("merge commit present");
    assert_eq!(
        merge_commit.parents,
        vec![
            RevisionId::new(c2.to_string()),
            RevisionId::new(c3.to_string()),
        ]
    );

    let root_commit = full
        .commits
        .iter()
        .find(|commit| commit.id == RevisionId::new(c1.to_string()))
        .expect("root commit present");
    assert!(root_commit.parents.is_empty());
}

#[test]
fn dag_history_pagination_is_duplicate_free_and_immune_to_new_head_commits() {
    let dir = tempdir().expect("create tempdir");
    let raw = gix::init(dir.path()).expect("init repository");

    let c1 = write_commit(&raw, "scene.usda", b"#1", &[], "c1", 1_000);
    let c2 = write_commit(&raw, "scene.usda", b"#2", &[c1], "c2", 2_000);
    let c3 = write_commit(&raw, "scene.usda", b"#3", &[c2], "c3", 3_000);
    let c4 = write_commit(&raw, "scene.usda", b"#4", &[c2], "c4", 4_000);
    let c5 = write_commit(&raw, "scene.usda", b"#5", &[c3, c4], "c5 merge", 5_000);
    update_ref(&raw, "refs/heads/main", c5);

    let repository = Repository::open(dir.path()).expect("open repository");
    let initial_tips = vec![RevisionId::new(c5.to_string())];

    // Empty tips and zero page_size return empty pages cleanly.
    let zero_page = repository
        .dag_history_page(&initial_tips, None, 0)
        .expect("zero page size");
    assert!(zero_page.commits.is_empty());
    assert!(!zero_page.has_more);
    assert!(zero_page.next_cursor.is_none());
    assert_eq!(zero_page.total_loaded, 0);

    let empty_tips = repository
        .dag_history_page(&[], None, 5)
        .expect("empty tips");
    assert!(empty_tips.commits.is_empty());
    assert!(!empty_tips.has_more);
    assert!(empty_tips.next_cursor.is_none());
    assert_eq!(empty_tips.total_loaded, 0);

    // Page 1: commits [c5, c4]
    let page1 = repository
        .dag_history_page(&initial_tips, None, 2)
        .expect("load page 1");
    assert_eq!(page1.commits.len(), 2);
    assert!(page1.has_more);
    assert_eq!(page1.total_loaded, 2);
    let cursor1 = page1.next_cursor.clone().expect("page 1 cursor");
    assert!(cursor1.starts_with("v1:2:"));

    // Add a brand-new commit on main AFTER page 1 was fetched!
    let c6 = write_commit(&raw, "scene.usda", b"#6", &[c5], "c6 concurrent", 6_000);
    update_ref(&raw, "refs/heads/main", c6);

    // Page 2 using cursor1 must continue from the immutable c5 anchor without c6,
    // without duplicates, and without skipping any commit.
    let page2 = repository
        .dag_history_page(&[RevisionId::new(c6.to_string())], Some(&cursor1), 2)
        .expect("load page 2 with cursor1");
    assert_eq!(page2.commits.len(), 2);
    assert!(page2.has_more);
    assert_eq!(page2.total_loaded, 4);
    let cursor2 = page2.next_cursor.clone().expect("page 2 cursor");
    assert!(cursor2.starts_with("v1:4:"));

    // Page 3: final commit [c1]
    let page3 = repository
        .dag_history_page(&[], Some(&cursor2), 2)
        .expect("load page 3 with cursor2");
    assert_eq!(page3.commits.len(), 1);
    assert!(!page3.has_more);
    assert!(page3.next_cursor.is_none());
    assert_eq!(page3.total_loaded, 5);

    let all_ids: Vec<RevisionId> = page1
        .commits
        .iter()
        .chain(page2.commits.iter())
        .chain(page3.commits.iter())
        .map(|commit| commit.id.clone())
        .collect();
    let unique_ids: HashSet<&RevisionId> = all_ids.iter().collect();
    assert_eq!(
        unique_ids.len(),
        all_ids.len(),
        "pages must not duplicate commits"
    );
    assert_eq!(
        all_ids,
        vec![
            RevisionId::new(c5.to_string()),
            RevisionId::new(c4.to_string()),
            RevisionId::new(c3.to_string()),
            RevisionId::new(c2.to_string()),
            RevisionId::new(c1.to_string()),
        ]
    );
    assert!(!all_ids.contains(&RevisionId::new(c6.to_string())));
}

#[test]
fn dag_history_rejects_malformed_and_unknown_cursors() {
    let dir = tempdir().expect("create tempdir");
    let raw = gix::init(dir.path()).expect("init repository");

    let blob_id = raw
        .write_blob(b"not a commit")
        .expect("write blob")
        .detach();
    let c1 = write_commit(&raw, "scene.usda", b"#1", &[], "c1", 100);
    update_ref(&raw, "refs/heads/main", c1);

    let repository = Repository::open(dir.path()).expect("open repository");
    let valid_oid = c1.to_string();
    let invalid_cursors = [
        "".to_owned(),
        "not-a-cursor".to_owned(),
        format!("v2:1:{valid_oid}"),
        format!("v1:0:{valid_oid}"),
        format!("v1:-1:{valid_oid}"),
        format!("v1:abc:{valid_oid}"),
        "v1:1:".to_owned(),
        format!("v1:1:{valid_oid},"),
        format!("v1:1:,{valid_oid}"),
        "v1:1:HEAD".to_owned(),
        "v1:1:main".to_owned(),
        "v1:1:deadbeef".to_owned(),
        "v1:1:ffffffffffffffffffffffffffffffffffffffff".to_owned(),
        format!("v1:1:{blob_id}"),
    ];

    for bad_cursor in &invalid_cursors {
        let result = repository.dag_history_page(&[], Some(bad_cursor), 10);
        assert!(
            matches!(result, Err(Error::InvalidRevisionSpec(_))),
            "expected InvalidRevisionSpec for cursor {bad_cursor:?}, got {result:?}"
        );
    }
}

#[test]
fn tags_lists_lightweight_and_annotated_commit_tags_sorted_and_skips_non_commits() {
    let dir = tempdir().expect("create tempdir");
    let raw = gix::init(dir.path()).expect("init repository");

    let c1 = write_commit(&raw, "scene.usda", b"#1", &[], "c1", 100);
    let c2 = write_commit(&raw, "scene.usda", b"#2", &[c1], "c2", 200);
    let blob_id = raw.write_blob(b"raw payload").expect("write blob").detach();

    // Lightweight tag
    update_ref(&raw, "refs/tags/v0.1", c1);

    // Annotated tag pointing to c2
    let annotated = Tag {
        target: c2,
        target_kind: Kind::Commit,
        name: "v1.0".into(),
        tagger: Some(make_signature(250)),
        message: "Release 1.0".into(),
        signature: None,
    };
    let annotated_oid = raw
        .write_object(&annotated)
        .expect("write annotated tag")
        .detach();
    update_ref(&raw, "refs/tags/release/v1.0", annotated_oid);

    // Non-commit tag pointing to a blob (must be skipped gracefully)
    update_ref(&raw, "refs/tags/blob-only", blob_id);

    let repository = Repository::open(dir.path()).expect("open repository");
    let tags = repository.tags().expect("list local tags");

    assert_eq!(
        tags,
        vec![
            TagInfo {
                name: "release/v1.0".to_owned(),
                target: RevisionId::new(c2.to_string()),
            },
            TagInfo {
                name: "v0.1".to_owned(),
                target: RevisionId::new(c1.to_string()),
            },
        ]
    );
}

#[test]
fn dag_history_page_clamps_total_loaded_for_over_offset_cursor() {
    let dir = tempdir().expect("create tempdir");
    let raw = gix::init(dir.path()).expect("init repository");

    let c1 = write_commit(&raw, "scene.usda", b"#1", &[], "c1", 100);
    let c2 = write_commit(&raw, "scene.usda", b"#2", &[c1], "c2", 200);
    let c3 = write_commit(&raw, "scene.usda", b"#3", &[c2], "c3", 300);
    let c4 = write_commit(&raw, "scene.usda", b"#4", &[c3], "c4", 400);
    let c5 = write_commit(&raw, "scene.usda", b"#5", &[c4], "c5", 500);
    update_ref(&raw, "refs/heads/main", c5);

    let repository = Repository::open(dir.path()).expect("open repository");
    let tips = vec![RevisionId::new(c5.to_string())];
    let over_cursor = format!("v1:999:{c5}");
    let page = repository
        .dag_history_page(&tips, Some(&over_cursor), 10)
        .expect("over-offset cursor returns bounded empty page");

    assert!(page.commits.is_empty());
    assert!(!page.has_more);
    assert!(page.next_cursor.is_none());
    assert_eq!(page.total_loaded, 5);
}
