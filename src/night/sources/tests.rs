use time::Month;

use super::*;
use crate::night::util;
use crate::night::util::testutil::TempDir;

fn at() -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH
        .replace_year(2026)
        .unwrap()
        .replace_month(Month::December)
        .unwrap()
        .replace_day(8)
        .unwrap()
}

fn texts(body: &str) -> Vec<String> {
    lines_with_ideas(body, "markdown", "~/notes/inbox.md", at(), None)
        .into_iter()
        .map(|i| i.text)
        .collect()
}

fn items(body: &str) -> Vec<Item> {
    lines_with_ideas(body, "markdown", "~/notes/inbox.md", at(), None)
}

#[test]
fn boxes_markers_and_items_under_idea_headings_are_read() {
    let body = r#"---
title: Inbox
tags: [home]
---
# Inbox
- [ ] Add a dark mode to the menu bar app
- [x] Add a light mode
- [-] Cancelled: rewrite the sync engine from scratch today
- [>] Moved: port the tray icon to Windows and Linux too
- [/] Half done: write the launch post for the side project
- TODO: write the launch post
- **Idea:** a tray icon that shows the tokens left
1. Next steps - ship it
* a list item that is too short
## Ideas
- a menu bar app that shows the tokens left
- ~~an idea that was crossed out whole~~
## Done
- this one is done and long enough to read otherwise
## Next steps
- [ ] ship the decoder ring
"#;
    assert_eq!(
        texts(body),
        [
            "(under \"Inbox\") Add a dark mode to the menu bar app",
            "(under \"Inbox\") Half done: write the launch post for the side project",
            "(under \"Inbox\") TODO: write the launch post",
            "(under \"Inbox\") **Idea:** a tray icon that shows the tokens left",
            "(under \"Inbox\") Next steps - ship it",
            "(under \"Ideas\") a menu bar app that shows the tokens left",
            "(under \"Next steps\") ship the decoder ring",
        ]
    );
    let found = items(body);
    assert_eq!(found[0].weight, 3.0);
    assert_eq!(found[0].location, "~/notes/inbox.md:6");
    assert_eq!(found[3].weight, 2.5);
    assert_eq!(found[5].weight, 2.5);
}

#[test]
fn code_fences_comments_and_bookkeeping_are_not_read() {
    let body = r#"# Notes
<!-- - [ ] a task inside an HTML comment that is long enough -->
%%
- [ ] a task inside an Obsidian comment that is long enough
%%
```md
- [ ] a task inside a code fence that is long enough
```
- [ ] a real task that continues
  on the next line
  and a third line that is ignored
id:: 6571a2b3-c2c4-4d1e-9f6a-1b2c3d4e5f60
SCHEDULED: <2026-12-09 Wed>
:LOGBOOK:
CLOCK: [2026-12-08 Mon 10:00]--[2026-12-08 Mon 11:00]
:END:
#+BEGIN_SRC rust
// TODO: a task inside an Org block that is long enough
#+END_SRC
<!-- a comment
that spans lines -->
- [ ] after the comment

#work is a tag, not a heading
- [ ] a task before ``` an inline fence marker
> - [ ] a task inside a quote, long enough to count as one
"#;
    assert_eq!(
        texts(body),
        [
            "(under \"Notes\") a real task that continues on the next line and a third line that is ignored",
            "(under \"Notes\") after the comment",
            "(under \"Notes\") a task before ``` an inline fence marker",
            "(under \"Notes\") a task inside a quote, long enough to count as one",
        ]
    );
}

#[test]
fn obsidian_tasks_signs_are_metadata_not_idea() {
    assert_eq!(
        texts("- [ ] Write the release notes 📅 2026-12-18 ⏫ 🔺 🆔 beta1 ⛔ alpha1 ➕ 2026-12-01"),
        vec!["Write the release notes"]
    );
    assert_eq!(
        texts("- [ ] Publish the post 🔁 every week on Friday when done 🏁 delete"),
        vec!["Publish the post"]
    );
    assert_eq!(
        texts("- [ ] Water the plants [due:: 2026-12-18] (repeat:: every day) [draft]"),
        vec!["Water the plants [draft]"]
    );
    // A sign in prose with no rule after it stays.
    assert_eq!(
        texts("- [ ] Add a 🔁 repeat button to the toolbar"),
        vec!["Add a 🔁 repeat button to the toolbar"]
    );
    assert_eq!(
        texts("- [ ] Document `[due:: tomorrow]` syntax for the team"),
        vec!["Document `[due:: tomorrow]` syntax for the team"]
    );
}

#[test]
fn logseq_blocks_and_callouts_are_read() {
    let body = r#"- ## Ideas
  - TODO [#A] Write the launch post for the side project
  - DONE Ship it already
  - LATER Learn the zither
  - a short one
  - a plain child block that is long enough to count as an idea
- ## Work
  - TODO a short task
> [!todo] Tonight
> - a callout item that is long enough to count
> [!note] Not a todo callout
> - a note callout item that is long enough to count
- Heading in a list
# Setext heading
Some text under it
 "#;
    let found = texts(body);
    assert_eq!(
        found,
        [
            "(under \"Ideas\") Write the launch post for the side project",
            "(under \"Ideas\") Learn the zither",
            "(under \"Ideas\") a short one",
            "(under \"Ideas\") a plain child block that is long enough to count as an idea",
            "(under \"Work\") a short task",
            "(under \"Work\") a callout item that is long enough to count",
        ]
    );
}

#[test]
fn headings_that_are_ideas_and_continuations() {
    let body = "# Notes\n## Idea: a menu bar app that shows the tokens left\nwith a tray icon too\n- and a list item that ends it\n## Rejected ideas\n- not under an ideas heading since it is rejected\n## Todoist export\n- a long enough line that is not under an ideas heading\n";
    assert_eq!(
        texts(body),
        [
            "(under \"Notes\") Idea: a menu bar app that shows the tokens left with a tray icon too",
            // The list item ends the continuation, then counts as an item under the idea heading.
            "(under \"Idea: a menu bar app that shows the tokens left\") and a list item that ends it",
        ]
    );
    // A setext heading and thematic breaks.
    // A heading stays in force across a thematic break.
    assert_eq!(
        texts("Ideas\n---\n- an item under a setext ideas heading, long enough\n---\n- an item after a thematic break, long enough"),
        [
            "(under \"Ideas\") an item under a setext ideas heading, long enough",
            "(under \"Ideas\") an item after a thematic break, long enough",
        ]
    );
}

#[test]
fn continuations_end_at_structured_lines() {
    assert_eq!(texts("- [ ] Publish the post\n[ref]: https://example.com\n[^1]: a footnote\n![alt](x.png)\n![[Embed.png]]\n<details>\n<summary>Summary</summary>\n| a | b |\n"), ["Publish the post"]);
    assert!(non_continuation_line("[ref]: https://example.com"));
    assert!(non_continuation_line("[^1]: footnote"));
    assert!(!non_continuation_line("[draft] text"));
    assert!(non_continuation_line("![alt](x.png)"));
    assert!(non_continuation_line("![[Embed.png]]"));
    assert_eq!(
        texts("- [ ] Publish the post\n![[Embed.png]]\n- [ ] Another task"),
        vec!["Publish the post", "Another task"]
    );
    assert!(non_continuation_line("![[Embed.png]]"), "embed");
    assert!(non_continuation_line("<details>"));
    assert!(non_continuation_line("<summary>Summary</summary>"));
    assert!(!non_continuation_line("<details>open</details> more"));
}

#[test]
fn a_vault_is_read_with_exclusions_and_repo_note_files() {
    let root = TempDir::new("vault");
    let vault = root.path().join("vault");
    std::fs::create_dir_all(vault.join("notes")).unwrap();
    std::fs::create_dir_all(vault.join("archive")).unwrap();
    std::fs::create_dir_all(vault.join("Private")).unwrap();
    std::fs::create_dir_all(vault.join("node_modules/x")).unwrap();
    std::fs::create_dir_all(vault.join("logseq")).unwrap();
    std::fs::write(vault.join("logseq/config.edn"), "").unwrap();
    std::fs::write(
        vault.join("logseq/pages.org.md"),
        "- [ ] a task in the logseq folder, long enough\n",
    )
    .unwrap();
    std::fs::write(
        vault.join("archive/old.md"),
        "- [ ] an archived task that is long enough\n",
    )
    .unwrap();
    std::fs::write(
        vault.join("Private/secret.md"),
        "- [ ] a private task that is long enough\n",
    )
    .unwrap();
    std::fs::write(
        vault.join("node_modules/x/README.md"),
        "- [ ] a task in node_modules, long enough\n",
    )
    .unwrap();
    std::fs::write(
        vault.join("notes/ideas.md"),
        "# Ideas\n- [ ] a menu bar app that shows the tokens left\n- [x] done thing\n",
    )
    .unwrap();
    std::fs::write(
        vault.join("notes/journal.md"),
        "- [ ] Write the launch post for the side project\n",
    )
    .unwrap();
    let repo = root.path().join("code/app");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(
        util::git(&repo, &["init", "-q"], std::time::Duration::from_secs(20))
            .unwrap()
            .ok
    );
    std::fs::write(repo.join("todo.md"), "- [ ] fix the flaky login test\n").unwrap();
    let sources: NightSourcesConfig = toml::from_str(&format!(
        "markdown = [\"{}\"]\nexclude = [\"{}\"]\nrepos = [\"{}\"]\nskip = [\"goose\", \"github\"]\n",
        vault.display(),
        vault.join("Private").display(),
        root.path().join("code").display()
    ))
    .unwrap();
    let ctx = Context {
        sources: &sources,
        home: root.path().to_path_buf(),
        config_dir: root.path().to_path_buf(),
        now: at(),
        days: 21,
        skip_under: root.path().join("night"),
    };
    let (items, files) = notes::markdown(&ctx, &[repo.clone()]);

    assert_eq!(files, 3);
    let mut texts: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
    texts.sort();
    assert_eq!(
        texts,
        [
            "(under \"Ideas\") a menu bar app that shows the tokens left",
            "Write the launch post for the side project",
            "fix the flaky login test",
        ]
    );
    assert_eq!(
        items
            .iter()
            .find(|i| i.text.starts_with("fix"))
            .unwrap()
            .repo
            .as_deref(),
        Some(repo.as_path())
    );
    // collect reads the notes and skips GitHub without gh.
    let (all, reports) = collect(&ctx, &[]);
    assert_eq!(all.len(), 3);
    let names: Vec<&str> = reports.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["markdown notes", "TODO comments"]);
    assert_eq!(reports[0].note, "3 files");
    assert_eq!(reports[1].items, 0);
    // A source that is off is not read.
    let sources: NightSourcesConfig = toml::from_str(&format!(
        "markdown = [\"{}\"]\nskip = [\"markdown\"]\n",
        vault.display()
    ))
    .unwrap();
    let ctx = Context {
        sources: &sources,
        ..ctx
    };
    let (_, reports) = collect(&ctx, &[]);
    assert!(reports.iter().all(|r| r.name != "markdown notes"));
}

#[test]
fn exclusions_follow_real_paths() {
    let root = TempDir::new("exclude");
    std::fs::create_dir_all(root.path().join("notes/sub")).unwrap();
    let file = root.path().join("notes/sub/a.md");
    std::fs::write(&file, "x").unwrap();
    std::fs::write(root.path().join("notes/other.md"), "x").unwrap();
    let exclusions = excluded_paths(&Context {
        sources: &toml::from_str(&format!(
            "exclude = [\"{}\"]\n",
            root.path().join("notes/sub").display()
        ))
        .unwrap(),
        home: root.path().to_path_buf(),
        config_dir: root.path().to_path_buf(),
        now: at(),
        days: 21,
        skip_under: root.path().join("night"),
    });
    assert_eq!(exclusions.len(), 1);
    assert!(excluded(&file, &exclusions));
    assert!(excluded(&root.path().join("notes/sub"), &exclusions));
    assert!(!excluded(&root.path().join("notes/other.md"), &exclusions));
    assert!(!excluded(&root.path().join("notes/other.md"), &[]));
    assert!(excluded(&root.path().join("none/none.md"), &exclusions));
    assert_eq!(git_root(&file), None);
}
