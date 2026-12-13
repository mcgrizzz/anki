// Copyright: Anki Software, LLC and contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Behavioral baseline for one review on the legacy (SM-2) path and one on
//! the FSRS path, including undo. The expected snapshots were recorded on
//! upstream 2f4046bf0 and must not change when scheduling code is moved
//! behind new interfaces.
//!
//! Time is controlled the same way as the sibling tests: cards are aged by
//! rewriting their stored fields, and the tests skip near the daily cutoff.
//! Fuzz is disabled in Rust tests (see `get_fuzz_seed_for_id_and_reps`).
//! Volatile values (ids, mtime, usn, absolute timestamps) are left out of the
//! snapshots or written relative to "now" and "today".

use std::fmt::Write;

use super::*;
use crate::card::CardType;
use crate::card::FsrsMemoryState;

const SECS_PER_DAY: i64 = 86_400;

#[derive(Clone, Copy, Debug)]
enum Algorithm {
    Legacy,
    Fsrs,
}

/// A collection with a single Basic card, FSRS on or off.
fn collection_with_one_card(algorithm: Algorithm) -> Result<(Collection, CardId)> {
    let mut col = Collection::new();
    if matches!(algorithm, Algorithm::Fsrs) {
        col.set_config_bool(BoolKey::Fsrs, true, false)?;
    }
    let nt = col.get_notetype_by_name("Basic")?.unwrap();
    let mut note = nt.new_note();
    col.add_note(&mut note, DeckId(1))?;
    let card_id = col.get_first_card().id;
    col.clear_study_queues();
    Ok((col, card_id))
}

/// Let the card's scheduled interval pass, so it is due today, without going
/// through the scheduler. Legacy derives elapsed days from `due` and
/// `interval`; FSRS from `last_review_time`. Both are moved.
fn age_review_card_until_due(col: &mut Collection, card_id: CardId) -> Result<()> {
    let today = col.timing_today()?.days_elapsed as i32;
    let mut card = col.storage.get_card(card_id)?.unwrap();
    assert_eq!(
        card.queue,
        CardQueue::Review,
        "only review cards can be aged"
    );
    card.due = today;
    card.last_review_time = Some(TimestampSecs(
        TimestampSecs::now().0 - card.interval as i64 * SECS_PER_DAY,
    ));
    col.storage.update_card(&card)?;
    col.clear_study_queues();
    Ok(())
}

/// Counts, the next card's queue kind, its four previews and their labels.
fn queue_snapshot(col: &mut Collection) -> Result<String> {
    let queued = col.get_queued_cards(1, false)?;
    let mut out = format!(
        "counts new={} learn={} review={}\n",
        queued.new_count, queued.learning_count, queued.review_count
    );
    match queued.cards.first() {
        None => out.push_str("next: none\n"),
        Some(next) => {
            let labels = col.describe_next_states(&next.states)?;
            writeln!(out, "next: {:?}", next.kind).unwrap();
            writeln!(out, "  current {}", state_snapshot(next.states.current)).unwrap();
            for (name, state, label) in [
                ("again", next.states.again, &labels[0]),
                ("hard", next.states.hard, &labels[1]),
                ("good", next.states.good, &labels[2]),
                ("easy", next.states.easy, &labels[3]),
            ] {
                writeln!(out, "  {name:<5} [{label}] {}", state_snapshot(state)).unwrap();
            }
        }
    }
    Ok(out)
}

/// A card state without `elapsed_secs`, which depends on wall-clock time.
fn state_snapshot(state: CardState) -> String {
    let memory = |m: Option<FsrsMemoryState>| match m {
        Some(m) => format!(" s={:.4} d={:.4}", m.stability, m.difficulty),
        None => String::new(),
    };
    match state {
        CardState::Normal(NormalState::New(s)) => format!("New pos={}", s.position),
        CardState::Normal(NormalState::Learning(s)) => format!(
            "Learning steps={} secs={}{}",
            s.remaining_steps,
            s.scheduled_secs,
            memory(s.memory_state)
        ),
        CardState::Normal(NormalState::Review(s)) => format!(
            "Review days={} elapsed={} ease={:.2} lapses={} leeched={}{}",
            s.scheduled_days,
            s.elapsed_days,
            s.ease_factor,
            s.lapses,
            s.leeched,
            memory(s.memory_state)
        ),
        CardState::Normal(NormalState::Relearning(s)) => format!(
            "Relearning steps={} secs={} review_days={} lapses={}{}",
            s.learning.remaining_steps,
            s.learning.scheduled_secs,
            s.review.scheduled_days,
            s.review.lapses,
            memory(s.review.memory_state)
        ),
        CardState::Filtered(f) => format!("Filtered {f:?}"),
    }
}

/// Stored card fields that scheduling owns, with `due` made relative.
fn card_snapshot(col: &mut Collection, card_id: CardId) -> Result<String> {
    let card = col.storage.get_card(card_id)?.unwrap();
    let due = match card.queue {
        // intraday learning: due is a unix timestamp in seconds
        CardQueue::Learn | CardQueue::PreviewRepeat => {
            let secs = card.due as i64 - TimestampSecs::now().0;
            format!("now+{}m", (secs + 30).div_euclid(60))
        }
        // interday: due is a day number
        CardQueue::Review | CardQueue::DayLearn => {
            let today = col.timing_today()?.days_elapsed as i32;
            format!("today+{}d", card.due - today)
        }
        _ => format!("{}", card.due),
    };
    let memory = card
        .memory_state
        .map(|m| format!(" s={:.4} d={:.4}", m.stability, m.difficulty))
        .unwrap_or_default();
    Ok(format!(
        "card type={:?} queue={:?} due={} ivl={} ease={} reps={} lapses={} left={} \
         dr={:?} decay={:?} reviewed={}{}\n",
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
        memory
    ))
}

fn revlog_snapshot(col: &mut Collection, card_id: CardId) -> Result<String> {
    let mut out = String::new();
    for entry in col.storage.get_revlog_entries_for_card(card_id)? {
        writeln!(
            out,
            "revlog button={} ivl={} last_ivl={} factor={} kind={:?}",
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

fn full_snapshot(col: &mut Collection, card_id: CardId) -> Result<String> {
    Ok(format!(
        "{}{}{}",
        card_snapshot(col, card_id)?,
        revlog_snapshot(col, card_id)?,
        queue_snapshot(col)?
    ))
}

/// Answer the top card with Good, then undo. Returns the snapshots before and
/// after the answer, and checks that undo restores the stored card, the
/// revlog, the counts and the next card exactly.
fn answer_good_then_undo(col: &mut Collection, card_id: CardId) -> Result<(String, String)> {
    let before_card = col.storage.get_card(card_id)?.unwrap();
    let before = full_snapshot(col, card_id)?;

    let answered = col.answer_good();
    assert_eq!(answered.card_id, card_id, "expected the only card on top");
    let after = full_snapshot(col, card_id)?;

    col.undo()?;
    let after_undo_card = col.storage.get_card(card_id)?.unwrap();
    assert_eq!(
        after_undo_card, before_card,
        "undo must restore every card field"
    );
    assert_eq!(
        full_snapshot(col, card_id)?,
        before,
        "undo must restore revlog and queue"
    );

    Ok((before, after))
}

fn check(algorithm: Algorithm, scenario: &str, actual: &str, expected: &str) {
    assert_eq!(
        actual.trim(),
        expected.trim(),
        "\n{algorithm:?} {scenario} snapshot changed.\nactual:\n{actual}\nexpected:\n{expected}"
    );
}

fn new_card_good_then_undo(algorithm: Algorithm, before: &str, after: &str) -> Result<()> {
    let (mut col, card_id) = collection_with_one_card(algorithm)?;
    if col.timing_today()?.near_cutoff() {
        return Ok(());
    }
    let (actual_before, actual_after) = answer_good_then_undo(&mut col, card_id)?;
    check(algorithm, "new card, before Good", &actual_before, before);
    check(algorithm, "new card, after Good", &actual_after, after);
    Ok(())
}

fn review_card_good_then_undo(algorithm: Algorithm, before: &str, after: &str) -> Result<()> {
    let (mut col, card_id) = collection_with_one_card(algorithm)?;
    if col.timing_today()?.near_cutoff() {
        return Ok(());
    }
    // Graduate straight to review, then let its interval pass.
    col.answer_easy();
    let card = col.storage.get_card(card_id)?.unwrap();
    assert_eq!(card.ctype, CardType::Review);
    age_review_card_until_due(&mut col, card_id)?;

    let (actual_before, actual_after) = answer_good_then_undo(&mut col, card_id)?;
    check(
        algorithm,
        "review card, before Good",
        &actual_before,
        before,
    );
    check(algorithm, "review card, after Good", &actual_after, after);
    Ok(())
}

#[test]
fn baseline_legacy_new_card_good_then_undo() -> Result<()> {
    new_card_good_then_undo(
        Algorithm::Legacy,
        r#"
card type=New queue=New due=1 ivl=0 ease=0 reps=0 lapses=0 left=0 dr=None decay=None reviewed=false
counts new=1 learn=0 review=0
next: New
  current New pos=1
  again [<1m] Learning steps=2 secs=60
  hard  [<6m] Learning steps=2 secs=330
  good  [<10m] Learning steps=1 secs=600
  easy  [4d] Review days=4 elapsed=0 ease=2.50 lapses=0 leeched=false
"#,
        r#"
card type=Learn queue=Learn due=now+10m ivl=0 ease=0 reps=1 lapses=0 left=1 dr=None decay=None reviewed=true
revlog button=3 ivl=-600 last_ivl=0 factor=0 kind=Learning
counts new=0 learn=1 review=0
next: Learning
  current Learning steps=1 secs=600
  again [<1m] Learning steps=2 secs=60
  hard  [<10m] Learning steps=1 secs=600
  good  [1d] Review days=1 elapsed=0 ease=2.50 lapses=0 leeched=false
  easy  [4d] Review days=4 elapsed=0 ease=2.50 lapses=0 leeched=false
"#,
    )
}

#[test]
fn baseline_legacy_review_card_good_then_undo() -> Result<()> {
    review_card_good_then_undo(
        Algorithm::Legacy,
        r#"
card type=Review queue=Review due=today+0d ivl=4 ease=2500 reps=1 lapses=0 left=0 dr=None decay=None reviewed=true
revlog button=4 ivl=4 last_ivl=0 factor=2500 kind=Learning
counts new=0 learn=0 review=1
next: Review
  current Review days=4 elapsed=4 ease=2.50 lapses=0 leeched=false
  again [<10m] Relearning steps=1 secs=600 review_days=1 lapses=1
  hard  [5d] Review days=5 elapsed=0 ease=2.35 lapses=0 leeched=false
  good  [10d] Review days=10 elapsed=0 ease=2.50 lapses=0 leeched=false
  easy  [13d] Review days=13 elapsed=0 ease=2.65 lapses=0 leeched=false
"#,
        r#"
card type=Review queue=Review due=today+10d ivl=10 ease=2500 reps=2 lapses=0 left=0 dr=None decay=None reviewed=true
revlog button=4 ivl=4 last_ivl=0 factor=2500 kind=Learning
revlog button=3 ivl=10 last_ivl=4 factor=2500 kind=Review
counts new=0 learn=0 review=0
next: none
"#,
    )
}

#[test]
fn baseline_fsrs_new_card_good_then_undo() -> Result<()> {
    new_card_good_then_undo(
        Algorithm::Fsrs,
        r#"
card type=New queue=New due=1 ivl=0 ease=0 reps=0 lapses=0 left=0 dr=None decay=None reviewed=false
counts new=1 learn=0 review=0
next: New
  current New pos=1
  again [<1m] Learning steps=2 secs=60 s=0.2120 d=6.4133
  hard  [<6m] Learning steps=2 secs=330 s=1.2931 d=5.1122
  good  [<10m] Learning steps=1 secs=600 s=2.3065 d=2.1181
  easy  [8d] Review days=8 elapsed=0 ease=2.50 lapses=0 leeched=false s=8.2956 d=1.0000
"#,
        r#"
card type=Learn queue=Learn due=now+10m ivl=0 ease=0 reps=1 lapses=0 left=1 dr=Some(0.9) decay=Some(0.154) reviewed=true s=2.3065 d=2.1180
revlog button=3 ivl=-600 last_ivl=0 factor=224 kind=Learning
counts new=0 learn=1 review=0
next: Learning
  current Learning steps=1 secs=600 s=2.3065 d=2.1180
  again [<1m] Learning steps=2 secs=60 s=0.7751 d=7.3945
  hard  [<10m] Learning steps=1 secs=600 s=2.3065 d=4.7528
  good  [2d] Review days=2 elapsed=0 ease=2.50 lapses=0 leeched=false s=2.3065 d=2.1111
  easy  [4d] Review days=4 elapsed=0 ease=2.50 lapses=0 leeched=false s=3.9461 d=1.0000
"#,
    )
}

#[test]
fn baseline_fsrs_review_card_good_then_undo() -> Result<()> {
    review_card_good_then_undo(
        Algorithm::Fsrs,
        r#"
card type=Review queue=Review due=today+0d ivl=8 ease=2500 reps=1 lapses=0 left=0 dr=Some(0.9) decay=Some(0.154) reviewed=true s=8.2956 d=1.0000
revlog button=4 ivl=8 last_ivl=0 factor=100 kind=Learning
counts new=0 learn=0 review=1
next: Review
  current Review days=8 elapsed=8 ease=2.50 lapses=0 leeched=false s=8.2956 d=1.0000
  again [<10m] Relearning steps=1 secs=600 review_days=1 lapses=1 s=1.3886 d=7.0270
  hard  [27d] Review days=27 elapsed=0 ease=2.35 lapses=0 leeched=false s=26.7042 d=4.0106
  good  [1.3mo] Review days=39 elapsed=0 ease=2.50 lapses=0 leeched=false s=38.9052 d=1.0000
  easy  [2.2mo] Review days=66 elapsed=0 ease=2.65 lapses=0 leeched=false s=65.6243 d=1.0000
"#,
        r#"
card type=Review queue=Review due=today+39d ivl=39 ease=2500 reps=2 lapses=0 left=0 dr=Some(0.9) decay=Some(0.154) reviewed=true s=38.9052 d=1.0000
revlog button=4 ivl=8 last_ivl=0 factor=100 kind=Learning
revlog button=3 ivl=39 last_ivl=8 factor=100 kind=Review
counts new=0 learn=0 review=0
next: none
"#,
    )
}
