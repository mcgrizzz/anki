// Copyright: Anki Software, LLC and contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Behavioral baseline for answering cards with each of the four buttons, on
//! the legacy (SM-2) path and on the FSRS path, each followed by undo. The
//! expected snapshots live in `baseline_snapshots/` and were recorded on
//! upstream 2f4046bf0. They must not change when scheduling code is moved
//! behind new interfaces.
//!
//! Set `ANKI_BASELINE_UPDATE=1` to rewrite the snapshot files instead of
//! failing. Only do that for a deliberate, reviewed behavior change.
//!
//! Time is controlled the same way as the sibling tests: cards are aged by
//! rewriting their stored fields, and the tests skip near the daily cutoff.
//! Fuzz is disabled in Rust tests (see `get_fuzz_seed_for_id_and_reps`).
//! Volatile values (ids, mtime, usn, absolute timestamps) are left out of the
//! snapshots or written relative to "now" and "today".

use std::fmt::Write;
use std::path::PathBuf;

use super::*;
use crate::card::CardType;
use crate::card::FsrsMemoryState;
use crate::scheduler::timing::is_unix_epoch_timestamp;
use crate::search::SortMode;

const SECS_PER_DAY: i64 = 86_400;
const UPDATE_ENV: &str = "ANKI_BASELINE_UPDATE";

#[derive(Clone, Copy, Debug)]
enum Algorithm {
    Legacy,
    Fsrs,
}

impl Algorithm {
    fn name(self) -> &'static str {
        match self {
            Algorithm::Legacy => "legacy",
            Algorithm::Fsrs => "fsrs",
        }
    }
}

/// The state of the collection just before the answer under test.
#[derive(Clone, Copy, Debug)]
enum Scenario {
    /// One new card.
    NewCard,
    /// One card in its first learning step (new, answered Again).
    LearningCard,
    /// One review card that is due today.
    ReviewCard,
    /// One card in relearning (review, answered Again).
    RelearningCard,
    /// Two new sibling cards, with "bury new siblings" on.
    SiblingsBuryNew,
    /// Two due review sibling cards, with "bury review siblings" on.
    SiblingsBuryReviews,
    /// One new card in a filtered deck that reschedules.
    FilteredNewCard,
    /// One due review card in a filtered deck that reschedules.
    FilteredReviewCard,
    /// One due review card in a filtered deck that does not reschedule
    /// (preview mode).
    FilteredPreviewReviewCard,
}

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Scenario::NewCard => "new_card",
            Scenario::LearningCard => "learning_card",
            Scenario::ReviewCard => "review_card",
            Scenario::RelearningCard => "relearning_card",
            Scenario::SiblingsBuryNew => "siblings_bury_new",
            Scenario::SiblingsBuryReviews => "siblings_bury_reviews",
            Scenario::FilteredNewCard => "filtered_new_card",
            Scenario::FilteredReviewCard => "filtered_review_card",
            Scenario::FilteredPreviewReviewCard => "filtered_preview_review_card",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Button {
    Again,
    Hard,
    Good,
    Easy,
}

const BUTTONS: [Button; 4] = [Button::Again, Button::Hard, Button::Good, Button::Easy];

// ---------------------------------------------------------------------------
// Setup

fn add_note(col: &mut Collection, notetype: &str) -> Result<()> {
    let nt = col.get_notetype_by_name(notetype)?.unwrap();
    let mut note = nt.new_note();
    // Both fields filled, so a reversed notetype generates both cards.
    note.set_field(0, "front")?;
    note.set_field(1, "back")?;
    col.add_note(&mut note, DeckId(1))?;
    col.clear_study_queues();
    Ok(())
}

fn update_default_config(col: &mut Collection, edit: impl FnOnce(&mut DeckConfig)) -> Result<()> {
    let mut conf = col.get_deck_config(DeckConfigId(1), false)?.unwrap();
    edit(&mut conf);
    col.storage.update_deck_conf(&conf)?;
    col.clear_study_queues();
    Ok(())
}

/// Answer the top card with Easy until no new cards remain, so every card
/// becomes a review card.
fn graduate_all_new_cards(col: &mut Collection) {
    while col.counts()[0] > 0 {
        col.answer_easy();
    }
}

/// Let every review card's scheduled interval pass, so it is due today,
/// without going through the scheduler. Legacy derives elapsed days from
/// `due` and `interval`; FSRS from `last_review_time`. Both are moved.
fn age_review_cards_until_due(col: &mut Collection) -> Result<()> {
    let today = col.timing_today()?.days_elapsed as i32;
    for card_id in all_card_ids(col)? {
        let mut card = col.storage.get_card(card_id)?.unwrap();
        if card.queue != CardQueue::Review {
            continue;
        }
        card.due = today;
        card.last_review_time = Some(TimestampSecs(
            TimestampSecs::now().0 - card.interval as i64 * SECS_PER_DAY,
        ));
        col.storage.update_card(&card)?;
    }
    col.clear_study_queues();
    Ok(())
}

/// Shift one card (by template) a further day into the past: due yesterday,
/// last reviewed a day earlier.
fn make_card_overdue_by_one_day(col: &mut Collection, template_idx: u16) -> Result<()> {
    for mut card in all_cards(col)? {
        if card.template_idx == template_idx {
            card.due -= 1;
            card.last_review_time = card
                .last_review_time
                .map(|t| TimestampSecs(t.0 - SECS_PER_DAY));
            col.storage.update_card(&card)?;
        }
    }
    col.clear_study_queues();
    Ok(())
}

/// Move every card in the default deck into a new filtered deck, which also
/// becomes the current deck.
fn build_filtered_deck(col: &mut Collection, reschedule: bool) -> Result<()> {
    let mut deck = col.get_or_create_filtered_deck(DeckId(0))?;
    deck.config.search_terms.truncate(1);
    deck.config.search_terms[0].search = "deck:Default".into();
    deck.config.reschedule = reschedule;
    col.add_or_update_filtered_deck(deck)?;
    col.clear_study_queues();
    Ok(())
}

/// A fresh collection in the scenario's starting state, or None when too
/// close to the daily cutoff for the snapshots to be stable.
fn setup(algorithm: Algorithm, scenario: Scenario) -> Result<Option<Collection>> {
    let mut col = Collection::new();
    if col.timing_today()?.near_cutoff() {
        return Ok(None);
    }
    if matches!(algorithm, Algorithm::Fsrs) {
        col.set_config_bool(BoolKey::Fsrs, true, false)?;
    }
    match scenario {
        Scenario::NewCard => add_note(&mut col, "Basic")?,
        Scenario::LearningCard => {
            add_note(&mut col, "Basic")?;
            col.answer_again();
        }
        Scenario::ReviewCard => {
            add_note(&mut col, "Basic")?;
            graduate_all_new_cards(&mut col);
            age_review_cards_until_due(&mut col)?;
        }
        Scenario::RelearningCard => {
            add_note(&mut col, "Basic")?;
            graduate_all_new_cards(&mut col);
            age_review_cards_until_due(&mut col)?;
            col.answer_again();
        }
        Scenario::SiblingsBuryNew => {
            update_default_config(&mut col, |c| c.inner.bury_new = true)?;
            add_note(&mut col, "Basic (and reversed card)")?;
        }
        Scenario::SiblingsBuryReviews => {
            add_note(&mut col, "Basic (and reversed card)")?;
            graduate_all_new_cards(&mut col);
            age_review_cards_until_due(&mut col)?;
            // Same-day reviews are ordered by fnvhash(id, mtime), which differs
            // between fresh collections. Make the front card one day overdue
            // so it is always shown first and its sibling is the one buried.
            make_card_overdue_by_one_day(&mut col, 0)?;
            update_default_config(&mut col, |c| c.inner.bury_reviews = true)?;
        }
        Scenario::FilteredNewCard => {
            add_note(&mut col, "Basic")?;
            build_filtered_deck(&mut col, true)?;
        }
        Scenario::FilteredReviewCard => {
            add_note(&mut col, "Basic")?;
            graduate_all_new_cards(&mut col);
            age_review_cards_until_due(&mut col)?;
            build_filtered_deck(&mut col, true)?;
        }
        Scenario::FilteredPreviewReviewCard => {
            add_note(&mut col, "Basic")?;
            graduate_all_new_cards(&mut col);
            age_review_cards_until_due(&mut col)?;
            build_filtered_deck(&mut col, false)?;
        }
    }
    if matches!(
        scenario,
        Scenario::SiblingsBuryNew | Scenario::SiblingsBuryReviews
    ) {
        assert_eq!(
            all_card_ids(&mut col)?.len(),
            2,
            "expected two sibling cards"
        );
    }
    col.clear_study_queues();
    Ok(Some(col))
}

// ---------------------------------------------------------------------------
// Snapshots

fn all_card_ids(col: &mut Collection) -> Result<Vec<CardId>> {
    let mut ids = col.search_cards("", SortMode::NoOrder)?;
    ids.sort();
    Ok(ids)
}

fn all_cards(col: &mut Collection) -> Result<Vec<Card>> {
    all_card_ids(col)?
        .into_iter()
        .map(|id| Ok(col.storage.get_card(id)?.unwrap()))
        .collect()
}

fn memory_snapshot(memory: Option<FsrsMemoryState>) -> String {
    match memory {
        Some(m) => format!(" s={:.4} d={:.4}", m.stability, m.difficulty),
        None => String::new(),
    }
}

/// A card state without `elapsed_secs`, which depends on wall-clock time.
fn state_snapshot(state: CardState) -> String {
    match state {
        CardState::Normal(normal) => normal_state_snapshot(normal),
        CardState::Filtered(FilteredState::Rescheduling(s)) => {
            format!("Rescheduling({})", normal_state_snapshot(s.original_state))
        }
        CardState::Filtered(FilteredState::Preview(s)) => {
            format!("Preview secs={} finished={}", s.scheduled_secs, s.finished)
        }
    }
}

fn normal_state_snapshot(state: NormalState) -> String {
    match state {
        NormalState::New(s) => format!("New pos={}", s.position),
        NormalState::Learning(s) => format!(
            "Learning steps={} secs={}{}",
            s.remaining_steps,
            s.scheduled_secs,
            memory_snapshot(s.memory_state)
        ),
        NormalState::Review(s) => format!(
            "Review days={} elapsed={} ease={:.2} lapses={} leeched={}{}",
            s.scheduled_days,
            s.elapsed_days,
            s.ease_factor,
            s.lapses,
            s.leeched,
            memory_snapshot(s.memory_state)
        ),
        NormalState::Relearning(s) => format!(
            "Relearning steps={} secs={} review_days={} lapses={}{}",
            s.learning.remaining_steps,
            s.learning.scheduled_secs,
            s.review.scheduled_days,
            s.review.lapses,
            memory_snapshot(s.review.memory_state)
        ),
    }
}

/// `due` or `original_due`, written relative to now or today when it is a
/// timestamp or a day number.
fn due_snapshot(due: i32, ctype: CardType, queue: CardQueue, today: i32) -> String {
    match queue {
        // intraday learning: a unix timestamp in seconds
        CardQueue::Learn | CardQueue::PreviewRepeat => {
            let secs = due as i64 - TimestampSecs::now().0;
            format!("now{:+}m", (secs + 30).div_euclid(60))
        }
        CardQueue::Review | CardQueue::DayLearn => format!("today{:+}d", due - today),
        // buried or suspended: interpret by card type
        CardQueue::Suspended | CardQueue::SchedBuried | CardQueue::UserBuried => match ctype {
            CardType::Review => format!("today{:+}d", due - today),
            _ => due.to_string(),
        },
        CardQueue::New => due.to_string(),
    }
}

/// Stored card fields that scheduling owns, with `due` made relative.
fn card_snapshot(card: &Card, label: &str, today: i32) -> String {
    let due = if card.original_deck_id.0 != 0 {
        // In a filtered deck, new and review cards hold their position in that
        // deck in `due`; once answered into a learning step, `due` is a
        // timestamp again. The home deck's due moves to `original_due`.
        let due = match card.queue {
            CardQueue::New | CardQueue::Review => format!("pos{}", card.due),
            queue => due_snapshot(card.due, card.ctype, queue, today),
        };
        let home_queue = match card.ctype {
            CardType::Review => CardQueue::Review,
            CardType::New => CardQueue::New,
            CardType::Learn | CardType::Relearn if is_unix_epoch_timestamp(card.original_due) => {
                CardQueue::Learn
            }
            CardType::Learn | CardType::Relearn => CardQueue::DayLearn,
        };
        format!(
            "{due} home_due={} deck=filtered",
            due_snapshot(card.original_due, card.ctype, home_queue, today)
        )
    } else {
        due_snapshot(card.due, card.ctype, card.queue, today)
    };
    // only shown when set, so snapshots of cards without it stay unchanged
    let custom_data = if card.custom_data.is_empty() {
        String::new()
    } else {
        format!(" custom_data={}", card.custom_data)
    };
    format!(
        "{label} type={:?} queue={:?} due={} ivl={} ease={} reps={} lapses={} left={} \
         dr={:?} decay={:?} reviewed={}{}{}\n",
        card.ctype,
        card.queue,
        due,
        card.interval,
        card.ease_factor,
        card.reps,
        card.lapses,
        card.remaining_steps,
        card.desired_retention,
        card.decay,
        card.last_review_time.is_some(),
        memory_snapshot(card.memory_state),
        custom_data
    )
}

fn revlog_snapshot(col: &mut Collection, card_id: CardId, label: &str) -> Result<String> {
    let mut out = String::new();
    for entry in col.storage.get_revlog_entries_for_card(card_id)? {
        writeln!(
            out,
            "{label} button={} ivl={} last_ivl={} factor={} kind={:?}",
            entry.button_chosen,
            entry.interval,
            entry.last_interval,
            entry.ease_factor,
            entry.review_kind
        )
        .unwrap();
    }
    Ok(out)
}

/// Counts, the next card's queue kind, its four previews and their labels.
fn queue_snapshot(col: &mut Collection, labels: &[(CardId, String)]) -> Result<String> {
    let queued = col.get_queued_cards(1, false)?;
    let mut out = format!(
        "counts new={} learn={} review={}\n",
        queued.new_count, queued.learning_count, queued.review_count
    );
    match queued.cards.first() {
        None => out.push_str("next: none\n"),
        Some(next) => {
            let buttons = col.describe_next_states(&next.states)?;
            let which = labels
                .iter()
                .find(|(id, label)| *id == next.card.id && !label.is_empty())
                .map(|(_, label)| format!(" {label}"))
                .unwrap_or_default();
            writeln!(out, "next:{which} {:?}", next.kind).unwrap();
            writeln!(out, "  current {}", state_snapshot(next.states.current)).unwrap();
            for (name, state, label) in [
                ("again", next.states.again, &buttons[0]),
                ("hard", next.states.hard, &buttons[1]),
                ("good", next.states.good, &buttons[2]),
                ("easy", next.states.easy, &buttons[3]),
            ] {
                writeln!(out, "  {name:<5} [{label}] {}", state_snapshot(state)).unwrap();
            }
        }
    }
    Ok(out)
}

/// Every card, every revlog row and the queue. With a single card the label
/// is just "card"/"revlog"; with several, cards are named by template.
fn full_snapshot(col: &mut Collection) -> Result<String> {
    let today = col.timing_today()?.days_elapsed as i32;
    let cards = all_cards(col)?;
    let labels: Vec<(CardId, String)> = cards
        .iter()
        .map(|c| {
            let label = if cards.len() == 1 {
                String::new()
            } else {
                format!("[{}]", c.template_idx)
            };
            (c.id, label)
        })
        .collect();
    let mut out = String::new();
    for (card, (_, label)) in cards.iter().zip(&labels) {
        out.push_str(&card_snapshot(card, &format!("card{label}"), today));
    }
    for (card, (_, label)) in cards.iter().zip(&labels) {
        out.push_str(&revlog_snapshot(col, card.id, &format!("revlog{label}"))?);
    }
    out.push_str(&queue_snapshot(col, &labels)?);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Running

/// Answer the top card with `button`, then undo. Returns the snapshot after
/// the answer, and checks that undo restores every stored card, the revlog,
/// the counts and the next card exactly.
fn answer_then_undo(col: &mut Collection, button: Button, before: &str) -> Result<String> {
    let before_cards = all_cards(col)?;

    match button {
        Button::Again => col.answer_again(),
        Button::Hard => col.answer_hard(),
        Button::Good => col.answer_good(),
        Button::Easy => col.answer_easy(),
    };
    let after = full_snapshot(col)?;

    col.undo()?;
    assert_eq!(
        all_cards(col)?,
        before_cards,
        "{button:?}: undo must restore every card field"
    );
    assert_eq!(
        full_snapshot(col)?,
        before,
        "{button:?}: undo must restore revlog and queue"
    );

    Ok(after)
}

fn snapshot_path(algorithm: Algorithm, scenario: Scenario) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/scheduler/answering/baseline_snapshots")
        .join(format!("{}_{}.snap", algorithm.name(), scenario.name()))
}

/// Split a snapshot file into its `== name` sections.
fn sections(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("== ") {
            out.push((name.to_string(), String::new()));
        } else if let Some((_, body)) = out.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    out
}

fn run_baseline(algorithm: Algorithm, scenario: Scenario) -> Result<()> {
    let mut actual = String::new();
    let mut first_before: Option<String> = None;

    for button in BUTTONS {
        let Some(mut col) = setup(algorithm, scenario)? else {
            return Ok(());
        };
        let before = full_snapshot(&mut col)?;
        match &first_before {
            None => {
                writeln!(actual, "== before\n{before}").unwrap();
                first_before = Some(before.clone());
            }
            Some(first) => assert_eq!(
                &before, first,
                "the starting state must not depend on which button is tested"
            ),
        }
        let after = answer_then_undo(&mut col, button, &before)?;
        writeln!(actual, "== after {button:?}\n{after}").unwrap();
    }

    check_snapshot_file(
        snapshot_path(algorithm, scenario),
        &format!("{} {}", algorithm.name(), scenario.name()),
        &actual,
    )
}

// ---------------------------------------------------------------------------
// Custom scheduling
//
// The reviewer's custom scheduling JavaScript receives the five states as
// JSON, may rewrite any of them (even turning one kind of state into another)
// and may attach custom data. Rust then rebuilds the current state, rejects
// the answer if it no longer matches the client's copy, applies the chosen
// state exactly as sent, and validates and stores the custom data.

/// What the client sends for the top card: (current, new state, rating,
/// custom data), derived from the states Rust offered.
type CustomAnswer = fn(&SchedulingStates) -> (CardState, CardState, Rating, Option<String>);

struct CustomCase {
    name: &'static str,
    start: Scenario,
    answer: CustomAnswer,
}

fn with_review_days(state: CardState, days: u32) -> CardState {
    match state {
        CardState::Normal(NormalState::Review(mut review)) => {
            review.scheduled_days = days;
            review.into()
        }
        other => panic!("expected a review state, got {other:?}"),
    }
}

fn with_learning_secs(state: CardState, secs: u32) -> CardState {
    match state {
        CardState::Normal(NormalState::Learning(mut learning)) => {
            learning.scheduled_secs = secs;
            learning.into()
        }
        other => panic!("expected a learning state, got {other:?}"),
    }
}

const CUSTOM_CASES: &[CustomCase] = &[
    CustomCase {
        name: "review Good with interval edited to 30 days",
        start: Scenario::ReviewCard,
        answer: |s| (s.current, with_review_days(s.good, 30), Rating::Good, None),
    },
    CustomCase {
        name: "new Again with delay edited to 5 minutes",
        start: Scenario::NewCard,
        answer: |s| {
            (
                s.current,
                with_learning_secs(s.again, 300),
                Rating::Again,
                None,
            )
        },
    },
    CustomCase {
        name: "new Good replaced by Easy's review state",
        start: Scenario::NewCard,
        answer: |s| (s.current, s.easy, Rating::Good, None),
    },
    CustomCase {
        name: "review Good with custom data",
        start: Scenario::ReviewCard,
        answer: |s| (s.current, s.good, Rating::Good, Some(r#"{"c":"1"}"#.into())),
    },
    CustomCase {
        name: "review Good with a custom data key over 8 bytes",
        start: Scenario::ReviewCard,
        answer: |s| {
            (
                s.current,
                s.good,
                Rating::Good,
                Some(r#"{"too_long_key":1}"#.into()),
            )
        },
    },
    CustomCase {
        name: "review Good with custom data that is not an object",
        start: Scenario::ReviewCard,
        answer: |s| (s.current, s.good, Rating::Good, Some("[1]".into())),
    },
    CustomCase {
        name: "review Good sent with a stale current state",
        start: Scenario::ReviewCard,
        answer: |s| (s.hard, s.good, Rating::Good, None),
    },
];

/// Answer the top card as the client describes. On success, return the
/// snapshot after the answer and check that undo restores everything. On
/// error, check that nothing was written and no undo step was added.
fn answer_custom_then_undo(
    col: &mut Collection,
    case: &CustomCase,
    before: &str,
) -> Result<String> {
    let before_cards = all_cards(col)?;
    let before_undo = col.undo_status();
    let queued = col.get_next_card()?.unwrap();
    let (current_state, new_state, rating, custom_data) = (case.answer)(&queued.states);
    let mut answer = CardAnswer {
        card_id: queued.card.id,
        current_state,
        new_state,
        rating,
        answered_at: TimestampMillis::now(),
        milliseconds_taken: 0,
        custom_data,
        from_queue: true,
    };

    if let Err(err) = col.answer_card(&mut answer) {
        // keep the cause, not the debug dump of states that may follow it
        let message = err.message(&col.tr);
        let cause = message.split(':').next().unwrap_or_default().trim();
        assert_eq!(
            all_cards(col)?,
            before_cards,
            "{}: rejected answer wrote cards",
            case.name
        );
        assert_eq!(
            full_snapshot(col)?,
            before,
            "{}: rejected answer changed state",
            case.name
        );
        // Errors roll back the transaction; record what happens to the
        // existing undo history rather than assume it.
        return Ok(format!(
            "rejected: {cause}\nundo before={:?} after={:?}\n",
            before_undo.undo,
            col.undo_status().undo
        ));
    }
    let after = full_snapshot(col)?;

    col.undo()?;
    assert_eq!(
        all_cards(col)?,
        before_cards,
        "{}: undo must restore every card field",
        case.name
    );
    assert_eq!(
        full_snapshot(col)?,
        before,
        "{}: undo must restore revlog and queue",
        case.name
    );
    Ok(after)
}

/// Compare `actual` with the snapshot file, rewriting it in update mode.
fn check_snapshot_file(path: PathBuf, label: &str, actual: &str) -> Result<()> {
    let expected = std::fs::read_to_string(&path).unwrap_or_default();
    if actual.trim() == expected.trim() {
        return Ok(());
    }
    if std::env::var_os(UPDATE_ENV).is_some() {
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, actual)?;
        return Ok(());
    }
    let expected_sections = sections(&expected);
    let mut report = String::new();
    for (name, body) in sections(actual) {
        let old = expected_sections
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, b)| b.as_str());
        if old.map(str::trim) != Some(body.trim()) {
            writeln!(
                report,
                "--- {name}\nactual:\n{body}expected:\n{}",
                old.unwrap_or("(missing)\n")
            )
            .unwrap();
        }
    }
    panic!(
        "\n{label} baseline changed ({}).\nSet {UPDATE_ENV}=1 to rewrite it if the change is \
         intended.\n\n{report}",
        path.display()
    );
}

fn run_custom_scheduling(algorithm: Algorithm) -> Result<()> {
    let mut actual = String::new();
    for case in CUSTOM_CASES {
        let Some(mut col) = setup(algorithm, case.start)? else {
            return Ok(());
        };
        let before = full_snapshot(&mut col)?;
        let after = answer_custom_then_undo(&mut col, case, &before)?;
        writeln!(actual, "== {} / before\n{before}", case.name).unwrap();
        writeln!(actual, "== {} / after\n{after}", case.name).unwrap();
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/scheduler/answering/baseline_snapshots")
        .join(format!("{}_custom_scheduling.snap", algorithm.name()));
    check_snapshot_file(
        path,
        &format!("{} custom_scheduling", algorithm.name()),
        &actual,
    )
}

#[test]
fn baseline_legacy_custom_scheduling() -> Result<()> {
    run_custom_scheduling(Algorithm::Legacy)
}

#[test]
fn baseline_fsrs_custom_scheduling() -> Result<()> {
    run_custom_scheduling(Algorithm::Fsrs)
}

macro_rules! baseline_tests {
    ($($name:ident: $algorithm:ident $scenario:ident;)*) => {$(
        #[test]
        fn $name() -> Result<()> {
            run_baseline(Algorithm::$algorithm, Scenario::$scenario)
        }
    )*};
}

baseline_tests! {
    baseline_legacy_new_card: Legacy NewCard;
    baseline_legacy_learning_card: Legacy LearningCard;
    baseline_legacy_review_card: Legacy ReviewCard;
    baseline_legacy_relearning_card: Legacy RelearningCard;
    baseline_legacy_siblings_bury_new: Legacy SiblingsBuryNew;
    baseline_legacy_siblings_bury_reviews: Legacy SiblingsBuryReviews;
    baseline_legacy_filtered_new_card: Legacy FilteredNewCard;
    baseline_legacy_filtered_review_card: Legacy FilteredReviewCard;
    baseline_legacy_filtered_preview_review_card: Legacy FilteredPreviewReviewCard;
    baseline_fsrs_new_card: Fsrs NewCard;
    baseline_fsrs_learning_card: Fsrs LearningCard;
    baseline_fsrs_review_card: Fsrs ReviewCard;
    baseline_fsrs_relearning_card: Fsrs RelearningCard;
    baseline_fsrs_siblings_bury_new: Fsrs SiblingsBuryNew;
    baseline_fsrs_siblings_bury_reviews: Fsrs SiblingsBuryReviews;
    baseline_fsrs_filtered_new_card: Fsrs FilteredNewCard;
    baseline_fsrs_filtered_review_card: Fsrs FilteredReviewCard;
    baseline_fsrs_filtered_preview_review_card: Fsrs FilteredPreviewReviewCard;
}
