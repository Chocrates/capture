//! The window's commands, asked directly.
//!
//! # One test, on purpose
//!
//! Every command finds its store through `CAPTURE_HOME` and its zone through
//! `TZ`, and both are process-global. Two `#[test]` functions pointing them at
//! different places would race, and the failure would look like a bug in the
//! thing under test rather than in the harness. So this is one test that walks
//! through a store, and the sections are labelled.
//!
//! # Why this file exists at all
//!
//! Until the crate had a library target, nothing could call these. The only
//! test over this crate reads `app.js` as *text*, which can check that the page
//! names a command and cannot check what the command does.
//!
//! That is not hypothetical. `ipc::agenda` built its day window in UTC, so
//! every evening appointment west of the meridian landed on the wrong day
//! while the terminal showed it correctly — a four-line mistake over a correct
//! store query, found by a person comparing two surfaces. The first assertion
//! below is the one that would have caught it.

use capture_desktop::ipc;

/// A scratch store, and the environment pointed at it.
///
/// `set_var` is unsafe in this edition because another thread may be reading
/// the environment. There is one thread here — that is what the single test
/// buys — and the alternative is spawning a process per assertion, which is
/// how this surface came to be untested in the first place.
fn point_at(dir: &std::path::Path, zone: &str) {
    unsafe {
        std::env::set_var("CAPTURE_HOME", dir);
        std::env::set_var("TZ", zone);
    }
}

#[test]
fn the_window_answers_what_the_store_holds() {
    let dir = std::env::temp_dir().join(format!("capture-ipc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    point_at(&dir, "America/Denver");

    let paths = capture_store::StorePaths::under(dir.clone());
    capture_store::store::create(&paths, 1_700_000_000_000).unwrap();

    // ---------------------------------------------------------------- agenda
    //
    // A day is the day the reader is in. 19:00 in Denver on the 5th is 01:00
    // UTC on the 6th, so a window built in UTC puts this on the wrong day —
    // which is exactly what it did.
    capture(&paths, "dinner 2026-10-05 19:00");
    capture_store::promote::settle(&paths).unwrap();

    let fifth = ipc::agenda("2026-10-05".into()).expect("the agenda answers");
    assert!(
        fifth.iter().any(|o| o.slug.starts_with("dinner")),
        "an evening appointment is missing from its own day: {fifth:?}"
    );
    let sixth = ipc::agenda("2026-10-06".into()).expect("the agenda answers");
    assert!(
        !sixth.iter().any(|o| o.slug.starts_with("dinner")),
        "an evening appointment appeared on the following day too: {sixth:?}"
    );

    // ----------------------------------------------------------------- tasks
    //
    // The three bands, with the undated one present: a task occupies no time,
    // so the agenda cannot hold it, and an undated task reached no window
    // surface at all until this command existed.
    let undated = capture(&paths, "send sarah the migration doc");
    capture_store::promote::as_task(&paths, &undated, None).unwrap();
    let overdue = capture(&paths, "pay the invoice");
    capture_store::promote::as_task(&paths, &overdue, Some("2020-01-01")).unwrap();

    let tasks = ipc::tasks().expect("the tasks answer");
    let band = |slug: &str| {
        tasks
            .iter()
            .find(|t| t.slug == slug)
            .map(|t| t.band)
            .unwrap_or("missing")
    };
    assert_eq!(band(&undated), "undated", "{tasks:?}");
    assert_eq!(band(&overdue), "overdue", "{tasks:?}");

    // ------------------------------------------------------------------ list
    //
    // Every line says which capture it came from. Without that the window can
    // draw a gathered list and tick nothing on it, because position 0 exists in
    // every capture under the tag.
    let shop_a = capture(&paths, "#shop: milk, eggs");
    let shop_b = capture(&paths, "#shop: milk, bread");
    capture_store::promote::settle(&paths).unwrap();

    let lines = ipc::list("shop".into()).expect("the list answers");
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(
        lines.iter().all(|l| !l.slug.is_empty()),
        "a line does not say which capture it came from: {lines:?}"
    );
    let from: std::collections::BTreeSet<&str> = lines.iter().map(|l| l.slug.as_str()).collect();
    assert_eq!(
        from,
        [shop_a.as_str(), shop_b.as_str()].into_iter().collect(),
        "the lines do not name both captures"
    );

    // Two items reading "milk", from different captures, told apart by where
    // they came from — which is the whole reason the slug is carried.
    let milk: Vec<&str> = lines
        .iter()
        .filter(|l| l.text == "milk")
        .map(|l| l.slug.as_str())
        .collect();
    assert_eq!(milk.len(), 2, "{lines:?}");
    assert_ne!(milk[0], milk[1], "identical items came from one capture");

    // ------------------------------------------------------------------ wiki
    //
    // `capture parent` is the one hand-made structure in the system, and the
    // sidebar is the only thing that reads it — so the command line can set a
    // parent and has nowhere to show it. That is deliberate (§3.7 stays bounded
    // by the filing reaching one list and nothing else), and it is also why
    // this is the only place the verb can be checked at all.
    let plan = capture(&paths, "how the migration goes");
    let steps = capture(&paths, "the rollback steps");
    let loose = capture(&paths, "a thought with no name");
    capture_store::promote::settle(&paths).unwrap();

    // A page is a note somebody aliased. Until then it is not in the sidebar,
    // whatever it is filed under.
    capture_store::mutate::set_parent(&paths, &steps, Some(&plan)).unwrap();
    let before = ipc::wiki_index().expect("the sidebar answers");
    assert!(
        !before
            .pages
            .iter()
            .any(|e| e.slug.as_deref() == Some(steps.as_str())),
        "an unaliased note is in the sidebar: {:?}",
        before.pages
    );

    alias(&paths, &plan, "migration");
    alias(&paths, &steps, "rollback");
    let index = ipc::wiki_index().expect("the sidebar answers");

    let page = |alias: &str| {
        index
            .pages
            .iter()
            .find(|e| e.name == alias)
            .unwrap_or_else(|| panic!("{alias} is not a page: {:?}", index.pages))
    };
    // Listed by the name somebody chose, and nested by the slug, because that
    // is what every other surface addresses a note by.
    assert_eq!(page("rollback").parent.as_deref(), Some(plan.as_str()));
    assert_eq!(page("rollback").slug.as_deref(), Some(steps.as_str()));
    assert_eq!(
        page("migration").parent,
        None,
        "the top of the tree has none"
    );
    // A page is one note, so there is nothing to count. A person has a count
    // and no slug; the two carry opposite halves and sharing one type is how
    // that gets confused.
    assert_eq!(page("migration").count, None);

    // Filing under a note that is not itself a page is allowed, and the branch
    // is still drawn — by slug, since there is no alias to show. Hiding it
    // would read as the move not having worked.
    capture_store::mutate::set_parent(&paths, &steps, Some(&loose)).unwrap();
    let refiled = ipc::wiki_index().expect("the sidebar answers");
    let moved = refiled.pages.iter().find(|e| e.name == "rollback").unwrap();
    assert_eq!(moved.parent.as_deref(), Some(loose.as_str()));

    // And back to the top, which is the reversal and the only way out of a
    // branch.
    capture_store::mutate::set_parent(&paths, &steps, None).unwrap();
    let top = ipc::wiki_index().expect("the sidebar answers");
    assert_eq!(
        top.pages
            .iter()
            .find(|e| e.name == "rollback")
            .unwrap()
            .parent,
        None,
        "a page could not be put back at the top"
    );

    // ------------------------------------------------------------------ mute
    //
    // §2.6: reversible from any device. This window could mute a note and had
    // no way to bring it back — `unmute` existed only in the terminal.
    let quiet = capture(&paths, "something to stop resurfacing");
    ipc::mute(quiet.clone()).expect("muting answers");
    assert!(ipc::note(quiet.clone()).unwrap().note.muted);
    ipc::unmute(quiet.clone()).expect("unmuting answers");
    assert!(
        !ipc::note(quiet.clone()).unwrap().note.muted,
        "unmuting from the window did not lift the mute"
    );
    assert!(
        ipc::unmute(quiet).is_err(),
        "unmuting a note that is not muted was accepted"
    );

    // ------------------------------------------------------------------ hour
    //
    // "gym every monday at 2" was a series at 2 am. The page asks instead, and
    // the answer goes into the text.
    let gym = capture(&paths, "go to the gym every monday at 2");
    capture_store::promote::settle(&paths).unwrap();
    assert_eq!(ipc::note(gym.clone()).unwrap().unclear_hour, Some(2));
    let text = ipc::settle_hour(gym.clone(), true).expect("answering answers");
    assert_eq!(text, "go to the gym every monday at 2pm");
    let page = ipc::note(gym).unwrap();
    assert_eq!(page.unclear_hour, None, "still asking after the answer");
    assert!(
        page.promotion
            .is_some_and(|p| p.descriptor.contains("14:00")),
        "the answer did not time the series"
    );

    // ---------------------------------------------------------------- pages
    //
    // Started by title, written, never read for dates, ticked by line, and
    // completed after each sigil (pages, 2026-10-13).
    let made = ipc::new_page("Trip packing".into(), None).expect("a page starts");
    assert_eq!(made.name.as_deref(), Some("trip-packing"));
    ipc::edit(
        "trip-packing".into(),
        "Trip packing\nflight friday 9am with @sam\n- [ ] passport\n[x] charger".into(),
    )
    .unwrap();
    capture_store::promote::settle(&paths).unwrap();
    let page = ipc::note("trip-packing".into()).unwrap();
    assert!(
        page.promotion.as_ref().is_some_and(|p| p.kind == "page"),
        "an edit re-read it"
    );
    let lines: Vec<(String, bool)> = page
        .note
        .items
        .iter()
        .map(|l| (l.text.clone(), l.done))
        .collect();
    assert_eq!(
        lines,
        vec![("passport".into(), false), ("charger".into(), true)]
    );
    // Each item says which line it was written on, so the window draws its tick
    // box there instead of the text and then the list again (2026-10-16).
    assert_eq!(page.item_lines, vec![2, 3]);
    let plain = capture(&paths, "groceries: milk, eggs");
    capture_store::promote::settle(&paths).unwrap();
    assert!(
        ipc::note(plain).unwrap().item_lines.is_empty(),
        "a list that is not a page is drawn as it was"
    );
    // A search result says what each note is, as the timeline row does. It
    // used to come back bare: no kind, no descriptor, no items (2026-10-18).
    let found = ipc::search("trip".into()).unwrap();
    let hit = found
        .iter()
        .find(|n| n.alias.as_deref() == Some("trip-packing"))
        .expect("the page is found");
    assert_eq!(hit.kind, "page");
    assert_eq!(hit.items.len(), 2);

    // What links here is listed by the linking page's name, not its slug.
    let weekend = ipc::new_page("Weekend".into(), None).unwrap();
    ipc::edit(
        weekend.slug.clone(),
        "Weekend\nbring [[trip-packing]]".into(),
    )
    .unwrap();
    capture_store::promote::settle(&paths).unwrap();
    let from = ipc::note("trip-packing".into()).unwrap().backlinks;
    assert_eq!(from.len(), 1);
    assert_eq!(from[0].alias.as_deref(), Some("weekend"));
    assert_eq!(
        ipc::completions("[[".into(), "trip".into()).unwrap(),
        vec!["trip-packing"]
    );
    assert_eq!(
        ipc::completions("@".into(), "sa".into()).unwrap(),
        vec!["sam"]
    );
    let dentist = capture(&paths, "dentist thursday 2pm");
    capture_store::promote::settle(&paths).unwrap();
    ipc::make_page(dentist.clone()).unwrap();
    assert!(
        ipc::note(dentist.clone())
            .unwrap()
            .promotion
            .is_some_and(|p| p.kind == "page")
    );
    assert_eq!(ipc::reread(dentist).unwrap(), "event");

    // Sam's own page, started from Sam's.
    let sams = ipc::new_page_for("@".into(), "sam".into(), "Sam".into()).unwrap();
    let ent = capture_store::projection::current(&paths)
        .unwrap()
        .entity("person", "sam")
        .unwrap()
        .expect("sam");
    let tgt = capture_store::projection::current(&paths)
        .unwrap()
        .resolve(&sams.slug)
        .unwrap();
    assert_eq!(ent.backing, tgt, "the page is not Sam's");

    // ------------------------------------------------------- a day left open
    //
    // A Thursday beside a Friday's date: asked on both days, answered from the
    // window, and a correction taken back (found in use on 2026-10-13).
    let zone = capture_time::Zone::new("America/Denver").unwrap();
    let now = jiff::Timestamp::now().as_millisecond();
    let friday = capture_time::next_weekday_on_or_after(now + 7 * 86_400_000, zone, 4).unwrap();
    let thursday = friday.plus_days(-1).unwrap();
    let therapy = capture(&paths, &format!("therapy thursday {friday} at 4pm"));
    capture_store::promote::settle(&paths).unwrap();
    let page = ipc::note(therapy.clone()).unwrap();
    assert_eq!(page.unclear_day.len(), 2, "asked on the note page");
    for day in [thursday, friday] {
        let rows = ipc::agenda(day.to_string()).unwrap();
        let row = rows
            .iter()
            .find(|r| r.slug == therapy)
            .unwrap_or_else(|| panic!("on {day}, asking"));
        assert_eq!(row.unclear_day, page.unclear_day);
    }
    let text = ipc::settle_day(therapy.clone(), 1).expect("answering answers");
    assert!(text.starts_with("therapy friday "), "{text}");
    assert!(ipc::note(therapy.clone()).unwrap().unclear_day.is_empty());

    capture_store::promote::correct(&paths, &therapy, capture_core::body::Promoted::Note).unwrap();
    assert!(
        ipc::note(therapy.clone())
            .unwrap()
            .promotion
            .is_some_and(|p| p.pinned)
    );
    assert_eq!(ipc::reread(therapy.clone()).unwrap(), "event");
    assert!(
        ipc::note(therapy)
            .unwrap()
            .promotion
            .is_some_and(|p| !p.pinned)
    );

    // ------------------------------------------------------- one occurrence
    //
    // Sick on Monday: this one's gym goes to Thursday at 10, from the window.
    let weekly = capture(&paths, "swim every tuesday at 7pm");
    capture_store::promote::settle(&paths).unwrap();
    // The real clock, as the window reads it: "today" and the occurrence
    // horizon are both measured from it.
    let today = capture_time::civil_date(
        jiff::Timestamp::now().as_millisecond(),
        capture_time::Zone::new("America/Denver").unwrap(),
    );
    let month = ipc::month(today.to_string()).expect("the month answers");
    assert_eq!(month.days.len() % 7, 0, "whole weeks");
    // This month and the next, so the last days of a month still find one.
    let following = ipc::month(month.next.clone()).unwrap();
    let (tuesday, row) = month
        .days
        .iter()
        .chain(following.days.iter())
        .filter(|d| d.busy && d.date >= today.to_string())
        .find_map(|d| {
            ipc::agenda(d.date.clone())
                .unwrap()
                .into_iter()
                .find(|o| o.slug == weekly)
                .map(|o| (d.date.clone(), o))
        })
        .expect("a Tuesday this month with the swim, marked busy");
    assert!(row.series);

    let said = ipc::preview_move(weekly.clone(), row.occ, "thursday 6pm".into()).unwrap();
    assert!(said.starts_with("Thu") && said.contains("18:00"), "{said}");
    assert!(
        ipc::agenda(tuesday.clone())
            .unwrap()
            .iter()
            .any(|o| o.slug == weekly),
        "previewing moved it"
    );
    assert_eq!(
        ipc::move_occurrence(weekly.clone(), row.occ, "thursday 6pm".into()).unwrap(),
        said
    );
    assert!(
        !ipc::agenda(tuesday.clone())
            .unwrap()
            .iter()
            .any(|o| o.slug == weekly)
    );

    ipc::restore_occurrence(weekly.clone(), row.occ).unwrap();
    ipc::skip_occurrence(weekly.clone(), row.occ).unwrap();
    let skipped = ipc::agenda(tuesday.clone())
        .unwrap()
        .into_iter()
        .find(|o| o.slug == weekly)
        .expect("listed, so Restore has a place");
    assert!(skipped.skipped);

    let _ = std::fs::remove_dir_all(&dir);
}

fn alias(paths: &capture_store::StorePaths, name: &str, alias: &str) {
    capture_store::mutate::set_alias(paths, name, Some(alias)).unwrap();
}

fn capture(paths: &capture_store::StorePaths, text: &str) -> String {
    let mut s = capture_store::session::Session::open_for_capture(paths.clone()).unwrap();
    let body = capture_store::session::capture_body(text).unwrap();
    s.capture(&body).unwrap().slug
}
