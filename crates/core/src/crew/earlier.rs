//! What an earlier session of a member still owes, and what its
//! successor is handed.
//!
//! A member's session ends and another takes its seat. What the first
//! one left is not nothing because its record ended: cards still name it,
//! and the checkout it worked in may hold commits that are in no other
//! branch, or changes that were never committed. A successor handed the
//! card and told to carry on, in another checkout, would start the work
//! again beside the work already done.
//!
//! So a seat keeps, for each run of each session it was bound to, what
//! that run left: where its record says it stood when it ended, and
//! typed evidence read from that checkout, which outlives the record.
//! One entry is one run. The first reading is held to where the run
//! stood; from then on the commit that was read is the subject, and
//! nothing that speaks of another commit, another branch or an earlier
//! moment adds to what is recorded of it. A later look at a checkout that
//! still holds that commit can only clear: commits it finds in their
//! target, changes it finds gone. A card passes to the successor only
//! when the checks here all hold; anything else is left where it is, named with why, and kept
//! until it is resolved or the person settles it. Nothing unresolved is
//! ever dropped for want of room, and nothing that could not be counted
//! or read is taken for nothing.
//!
//! Nothing here reads a checkout or moves a card. The daemon reads and
//! commits; these are the rules it commits by. Two things are the
//! daemon's that these rules cannot do for it. A card's facts ([`Card`])
//! are read under the lock that commits its hand-over, but where the work
//! is ([`Work`]) comes from a reading of a checkout made off that lock:
//! the reading is taken again before a card is handed over or an entry
//! retired on the strength of it, and [`Earlier::read_at`] says when the
//! one that stands was made. And an entry that still owes is kept against
//! whatever would fold or forget its record.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::seat::RunId;
use crate::{AgentId, TaskId};

/// The most earlier sessions a seat keeps. At the bound the resolved
/// ones are retired first; with every one unresolved, the member's start
/// is refused before another could be added.
pub const EARLIER: usize = 16;

/// What an earlier session left in the checkout it worked in, as it was
/// read: where, on what, and what in it is nowhere else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remains {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit these remains are of: the checkout's head when it was
    /// first read. From then on it is the subject, and stays it. Commits
    /// another session adds to a shared branch afterwards are not this
    /// run's, and a branch reset or made again elsewhere says nothing of
    /// this commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The branch its work is to go into, and where the two parted, as
    /// the branch review works them out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_base: Option<String>,
    /// Commits of its head that are not in its target. `None` where they
    /// could not be counted: there is no target to count against (a
    /// detached checkout), or no merge base. A count nobody took is not a
    /// count of none. A branch that is its own target (the project's
    /// shared checkout on its main branch, the ordinary case with no
    /// worktree) can be counted, and has none beyond itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmerged: Option<u32>,
    /// Whether it holds changes that are in no commit, untracked files
    /// among them. `None` where the status failed or was not taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted: Option<bool>,
    /// Another live session works in the same checkout: said, not
    /// assumed away. It is company, not work: who shares the checkout
    /// can change without the work changing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<AgentId>,
}

/// Where a run stood when it ended, by its record: the folder it worked
/// in, and the branch and commit the record last knew there. The first
/// reading of its checkout is held to this. A folder that was switched to
/// another branch before anyone looked says nothing of what the run left.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stood {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

impl Stood {
    /// A checkout of that folder, read as `remains`, stands where the
    /// run ended: on the branch its record knew, at the commit it knew
    /// or holding it (`holds`). What the record did not know cannot be
    /// held to.
    fn is_where(&self, remains: &Remains, holds: Option<&str>) -> bool {
        (self.branch.is_none() || self.branch == remains.branch)
            && (self.head.is_none() || self.head == remains.head || self.head.as_deref() == holds)
    }
}

/// What a checkout's remains come to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Left {
    /// Counted and listed, and nothing is there that is nowhere else.
    Nothing,
    /// Unmerged commits or uncommitted changes.
    Work,
    /// Nothing was found, and something could not be counted or listed.
    Unknown(String),
}

impl Remains {
    /// What these remains come to. Known work is work whatever else is
    /// unknown; nothing is nothing only when both facts were taken.
    pub fn left(&self) -> Left {
        if self.unmerged.is_some_and(|commits| commits > 0) || self.uncommitted == Some(true) {
            return Left::Work;
        }
        match (self.unmerged, self.uncommitted) {
            (Some(_), Some(_)) => Left::Nothing,
            (None, _) => {
                Left::Unknown("the commits it holds beyond its target could not be counted".into())
            }
            (_, None) => Left::Unknown("its uncommitted changes could not be listed".into()),
        }
    }

    /// The same subject: that folder, on that branch, at that commit.
    fn same_subject(&self, other: &Remains) -> bool {
        self.path == other.path && self.branch == other.branch && self.head == other.head
    }

    /// The same work: everything but the company.
    fn same_work(&self, other: &Remains) -> bool {
        self.path == other.path
            && self.branch == other.branch
            && self.head == other.head
            && self.target == other.target
            && self.merge_base == other.merge_base
            && self.unmerged == other.unmerged
            && self.uncommitted == other.uncommitted
    }

    /// Nothing is here that `before` did not have: the same subject and
    /// target, and each fact as it was, lower, or cleared. A fact that
    /// could be taken before and cannot now is not less.
    fn no_more_than(&self, before: &Remains) -> bool {
        let commits = match (before.unmerged, self.unmerged) {
            (was, now) if was == now => true,
            (Some(was), Some(now)) => now < was,
            (None, Some(0)) => true,
            _ => false,
        };
        let changes = before.uncommitted == self.uncommitted || self.uncommitted == Some(false);
        self.same_subject(before) && self.target == before.target && commits && changes
    }

    /// What `later` clears of these: a look at the same folder and
    /// branch, at a later commit of a checkout that still holds this one.
    /// It can only clear. The commits are cleared where it counts none
    /// beyond the same target, this commit being behind its head and so
    /// in the target too; the uncommitted changes where it lists none.
    /// What it holds beyond that is not this run's: another session's
    /// commits and changes add nothing. The subject stays this commit.
    fn cleared_by(&self, later: &Remains) -> Remains {
        let mut cleared = self.clone();
        if self.target.is_some() && self.target == later.target && later.unmerged == Some(0) {
            cleared.unmerged = Some(0);
        }
        if later.uncommitted == Some(false) {
            cleared.uncommitted = Some(false);
        }
        cleared
    }
}

/// What is known of the checkout an earlier session worked in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Observed {
    /// Its ending made an observation owed and none is made yet. It is
    /// unknown and unsettled from that moment, not "ended with nothing".
    Pending,
    Read {
        remains: Remains,
    },
    /// What the run left could not be read: the folder is gone, its git
    /// state could not be taken, or it no longer stands where the run
    /// ended ([`MOVED_SINCE_IT_ENDED`]). Owed, and the person's to settle;
    /// a later look that does find it where the run ended is still taken.
    Unreadable {
        why: String,
    },
    /// It worked in no checkout of the project.
    None,
}

/// What a look at an earlier session's checkout found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading {
    Remains {
        remains: Remains,
        /// A commit the checkout that was read is known to hold besides
        /// its head: it stands past that commit, with it behind. The
        /// daemon asks about the commit the entry is held to, the one the
        /// run's record last knew before a first reading and the one
        /// recorded after it, and names here the commit it asked about.
        /// `None` where the checkout does not hold it, that could not be
        /// told, or nothing was asked.
        holds: Option<String>,
    },
    /// The folder is gone, or its git state could not be taken.
    Unreadable { why: String },
    /// The folder it worked in is there and is no checkout of the
    /// project. A folder that is gone is [`Reading::Unreadable`], never
    /// this: a removed worktree's branch may still hold commits that are
    /// in no other, and this reading would hand its cards over with
    /// nothing said.
    None,
    /// This commit is in this target now. Asked of the repository, not of
    /// the checkout, which may stand elsewhere by now; it speaks only of
    /// the commit and the target it names, and is taken only where both
    /// are the ones recorded.
    HeadMerged { head: String, target: String },
}

/// What became of a reading offered to an entry ([`Earlier::observe`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// The evidence changed, and with it the entry's revision.
    Recorded,
    /// It says what is recorded already.
    Same,
    /// It does not speak for this entry, and what is recorded stands.
    Refused(&'static str),
}

pub const READING_OF_ANOTHER_RUN: &str = "the reading is of another run of this session";
pub const READING_OLDER: &str =
    "the reading was made before the one that stands, and does not replace it";
pub const READING_OF_ANOTHER_FOLDER: &str =
    "the reading is of another folder than the one its record says it worked in";
/// Why a checkout is unreadable though its folder was read: it stands
/// elsewhere than the run ended.
pub const MOVED_SINCE_IT_ENDED: &str = "its folder no longer stands where its record says the run ended: it is on another branch, or at a commit that does not hold the run's last one, so what the run left cannot be read from it";
pub const READING_OF_ANOTHER_COMMIT: &str = "the reading is of another folder, branch or commit than the one recorded; what was recorded stands until that commit is known to be in its target";
pub const READING_FOUND_LESS: &str =
    "what was found before stands; a reading that found no checkout does not replace it";
pub const NOTHING_RECORDED_TO_MERGE: &str =
    "no commit is recorded of its checkout that could have been merged";
pub const MERGED_ANOTHER_COMMIT: &str =
    "the commit said to be merged is not the one recorded of its checkout";
pub const NO_TARGET_RECORDED: &str =
    "no target is recorded for its branch, so nothing says what its commit would be merged into";
pub const MERGED_INTO_ANOTHER_TARGET: &str =
    "the commit is said to be in another branch than the target recorded for it";
pub const NO_CHECKOUT: &str = "it worked in no checkout of the project";

/// The person's word that what an earlier session left is dealt with. It
/// is their override, not evidence of a merge. It names what it clears,
/// and clears no more: the cards it lists by id, and the checkout as it
/// was read at the revision it names, of the run it names. It gives leave
/// neither to delete a checkout nor to stop anyone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settlement {
    pub by: String,
    pub at: DateTime<Utc>,
    pub note: String,
    /// The run it settles. The same session bound again is another run,
    /// and what it leaves is not settled by this.
    pub run: RunId,
    /// The cards it settles, each by id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<TaskId>,
    /// The checkout, as it was read at this revision of the entry.
    /// Evidence read since is newer than the settlement and is not
    /// cleared by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<u64>,
}

pub const SETTLES_ANOTHER_RUN: &str =
    "that settles another run of this session; this one ended since and is not settled by it";
pub const SETTLES_NOTHING: &str = "a settlement names the cards or the checkout it settles";
pub const SETTLES_A_CARD_NOT_ITS: &str =
    "a card it names is not an open card of this session; only what it still owes can be settled";
pub const SETTLES_OLDER_EVIDENCE: &str =
    "its checkout was read again since; look at what it holds now and settle that";
pub const NOTHING_READ_YET: &str = "its checkout has not been read yet: there is nothing to settle until it has been, or could not be";

/// What an earlier session still owes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Owed {
    /// Open cards that still name it and that the person has not
    /// settled.
    pub cards: Vec<TaskId>,
    /// Work in its checkout that is nowhere else, or a checkout that was
    /// not read, could not be read, or could not be counted.
    pub checkout: bool,
}

impl Owed {
    pub fn nothing(&self) -> bool {
        self.cards.is_empty() && !self.checkout
    }
}

/// One run of a session a seat was bound to, and what it left. A session
/// bound again and ended again is another run and another entry: this one
/// stays, with what it owes, until that is resolved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Earlier {
    pub agent: AgentId,
    /// The run of it that ended. An agent's id can come to name a later
    /// run (a session resumed under its own record); this cannot.
    pub run: RunId,
    pub name: String,
    pub runtime: String,
    pub ended_at: DateTime<Utc>,
    /// How it ended, in the record's own words.
    pub how: String,
    /// Where its record says it stood when it ended. Absent where it
    /// worked in no checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stood: Option<Stood>,
    pub observed: Observed,
    /// When the reading that stands was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<DateTime<Utc>>,
    /// Counted from one, and raised each time the evidence changes.
    pub revision: u64,
    /// The revision since which what is recorded has only become less:
    /// commits found in their target, changes found gone. A settlement of
    /// the checkout made at that revision or after still covers what is
    /// recorded, since it covered more. Absent where the latest change
    /// was not of that kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_since: Option<u64>,
    /// Every settlement made of it, each kept with its note and time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settled: Vec<Settlement>,
}

impl Earlier {
    /// A run that has just ended. Where its record says it stood in a
    /// checkout, that checkout is owed a reading; where it stood in
    /// none, it left none.
    pub fn ended(
        agent: AgentId,
        run: RunId,
        name: String,
        runtime: String,
        ended_at: DateTime<Utc>,
        how: String,
        stood: Option<Stood>,
    ) -> Self {
        let observed = match stood {
            Some(_) => Observed::Pending,
            None => Observed::None,
        };
        Self {
            agent,
            run,
            name,
            runtime,
            ended_at,
            how,
            stood,
            observed,
            read_at: None,
            revision: 1,
            cleared_since: None,
            settled: Vec::new(),
        }
    }

    /// The person settled this card for the run this entry is of.
    pub fn settled_card(&self, card: &TaskId) -> bool {
        self.settled
            .iter()
            .any(|settlement| settlement.run == self.run && settlement.cards.contains(card))
    }

    /// The person settled the checkout as it stands now, or as it stood
    /// when it held everything it holds now and more
    /// ([`Earlier::cleared_since`]).
    pub fn settled_checkout(&self) -> bool {
        let covering = self.cleared_since.unwrap_or(self.revision)..=self.revision;
        self.settled.iter().any(|settlement| {
            settlement.run == self.run
                && settlement
                    .checkout
                    .is_some_and(|revision| covering.contains(&revision))
        })
    }

    /// Take the person's settlement, if it speaks of this run, of cards
    /// that are owed and of the evidence as it stands. `open_cards` are
    /// the cards that name this session now and are neither ended nor
    /// archived: a card that is not among them is not owed, and a
    /// settlement of it would clear it before it ever was. Each
    /// settlement is kept.
    pub fn settle(
        &mut self,
        settlement: Settlement,
        open_cards: &[TaskId],
    ) -> Result<(), &'static str> {
        if settlement.run != self.run {
            return Err(SETTLES_ANOTHER_RUN);
        }
        if settlement.cards.is_empty() && settlement.checkout.is_none() {
            return Err(SETTLES_NOTHING);
        }
        if settlement
            .cards
            .iter()
            .any(|card| !open_cards.contains(card))
        {
            return Err(SETTLES_A_CARD_NOT_ITS);
        }
        if let Some(revision) = settlement.checkout {
            if revision != self.revision {
                return Err(SETTLES_OLDER_EVIDENCE);
            }
            if self.observed == Observed::Pending {
                return Err(NOTHING_READ_YET);
            }
        }
        self.settled.push(settlement);
        Ok(())
    }

    /// Its checkout still owes: work that is nowhere else, or a state
    /// nobody read, could read or could count, which is not known to be
    /// nothing.
    pub fn owes_checkout(&self) -> bool {
        let unsettled = match &self.observed {
            Observed::Pending | Observed::Unreadable { .. } => true,
            Observed::Read { remains } => remains.left() != Left::Nothing,
            Observed::None => false,
        };
        unsettled && !self.settled_checkout()
    }

    /// What it still owes. `open_cards` are the cards that still name it
    /// and are neither ended (done or cancelled) nor archived, which the
    /// board says; the ones the person settled are not owed.
    pub fn owes(&self, open_cards: &[TaskId]) -> Owed {
        Owed {
            cards: open_cards
                .iter()
                .filter(|card| !self.settled_card(card))
                .cloned()
                .collect(),
            checkout: self.owes_checkout(),
        }
    }

    /// Offer a reading of its checkout, made at `at` for run `run`.
    ///
    /// A reading speaks for the entry only where it is of this run and
    /// not older than the one that stands.
    ///
    /// The first one is held to where the run stood when it ended
    /// ([`Stood`]). Of another folder it is refused. Of that folder
    /// standing elsewhere (switched to another branch before anyone
    /// looked, or reset behind the run's last commit) it is not what the
    /// run left, and it is not nothing either: the entry becomes
    /// unreadable with that why ([`MOVED_SINCE_IT_ENDED`]), owed, the
    /// person's to settle, and still open to a later look that finds the
    /// folder where the run ended.
    ///
    /// From the first reading on, the commit that was read is the
    /// subject. A later reading of that folder, branch and commit
    /// replaces what is recorded. One made at a later commit of a
    /// checkout that still holds the recorded one can only clear
    /// ([`Remains::cleared_by`]): what else it shows is another session's.
    /// One of any other commit (the branch was reset, or made again
    /// elsewhere), of another branch or folder, or one that found less is
    /// refused, and the commits recorded are owed until that very commit
    /// is known to be in its target ([`Reading::HeadMerged`]), which
    /// clears the commits and leaves what was uncommitted as recorded.
    ///
    /// Who shares the checkout, and why an unreadable one could not be
    /// read, are kept up to date without that counting as new evidence.
    pub fn observe(&mut self, run: &RunId, reading: Reading, at: DateTime<Utc>) -> Taken {
        if *run != self.run {
            return Taken::Refused(READING_OF_ANOTHER_RUN);
        }
        if self.read_at.is_some_and(|read_at| at < read_at) {
            return Taken::Refused(READING_OLDER);
        }
        // What is recorded next, and whether it is only less than what
        // is recorded now.
        let (next, less) = match (&self.observed, reading) {
            (Observed::None, _) => return Taken::Refused(NO_CHECKOUT),
            (
                Observed::Read { remains },
                Reading::Remains {
                    remains: read,
                    holds,
                },
            ) => {
                if remains.same_subject(&read) {
                    let less = read.no_more_than(remains);
                    (Observed::Read { remains: read }, less)
                } else if remains.path == read.path
                    && remains.branch == read.branch
                    && remains.head.is_some()
                    && remains.head == holds
                {
                    let mut cleared = remains.cleared_by(&read);
                    if cleared.same_work(remains) {
                        return Taken::Refused(READING_OF_ANOTHER_COMMIT);
                    }
                    cleared.shared_with = read.shared_with;
                    (Observed::Read { remains: cleared }, true)
                } else {
                    return Taken::Refused(READING_OF_ANOTHER_COMMIT);
                }
            }
            (Observed::Read { remains }, Reading::HeadMerged { head, target }) => {
                if remains.head.as_deref() != Some(head.as_str()) {
                    return Taken::Refused(MERGED_ANOTHER_COMMIT);
                }
                let Some(recorded) = remains.target.as_deref() else {
                    return Taken::Refused(NO_TARGET_RECORDED);
                };
                if recorded != target {
                    return Taken::Refused(MERGED_INTO_ANOTHER_TARGET);
                }
                let mut merged = remains.clone();
                merged.unmerged = Some(0);
                (Observed::Read { remains: merged }, true)
            }
            (Observed::Read { .. }, Reading::Unreadable { .. } | Reading::None) => {
                return Taken::Refused(READING_FOUND_LESS);
            }
            (Observed::Pending | Observed::Unreadable { .. }, Reading::HeadMerged { .. }) => {
                return Taken::Refused(NOTHING_RECORDED_TO_MERGE);
            }
            (
                Observed::Pending | Observed::Unreadable { .. },
                Reading::Remains {
                    remains: read,
                    holds,
                },
            ) => {
                let Some(stood) = &self.stood else {
                    return Taken::Refused(NO_CHECKOUT);
                };
                if stood.path != read.path {
                    return Taken::Refused(READING_OF_ANOTHER_FOLDER);
                }
                if stood.is_where(&read, holds.as_deref()) {
                    (Observed::Read { remains: read }, false)
                } else {
                    let why = MOVED_SINCE_IT_ENDED.into();
                    (Observed::Unreadable { why }, false)
                }
            }
            (Observed::Pending | Observed::Unreadable { .. }, Reading::Unreadable { why }) => {
                (Observed::Unreadable { why }, false)
            }
            // Only where nothing was found yet: a look that could not
            // read the folder is not undone by one that found no folder.
            (Observed::Pending, Reading::None) => (Observed::None, false),
            (Observed::Unreadable { .. }, Reading::None) => {
                return Taken::Refused(READING_FOUND_LESS);
            }
        };
        self.read_at = Some(at);
        // Not new evidence of its work: the same thing found again, the
        // same work in other company, or another reason it cannot be
        // read. Kept up to date at the revision that stands, so that a
        // settlement of it stands too.
        let no_news = match (&self.observed, &next) {
            (Observed::Read { remains }, Observed::Read { remains: read }) => {
                remains.same_work(read)
            }
            (Observed::Unreadable { .. }, Observed::Unreadable { .. }) => true,
            (was, now) => was == now,
        };
        self.observed = next;
        if no_news {
            return Taken::Same;
        }
        self.cleared_since = less.then(|| self.cleared_since.unwrap_or(self.revision));
        self.revision += 1;
        Taken::Recorded
    }
}

/// Why a member cannot be given another session yet.
pub const EARLIER_FULL: &str = "sixteen earlier sessions of this member each still have work unsettled; settle one (`agentdocker team settle`) before it is started again";

/// Make room in a seat's earlier sessions for one more. `open_cards`
/// answers, for an entry, which cards still name its session and are
/// neither ended nor archived; whether an entry is resolved is asked of
/// the entry here ([`Earlier::owes`]), not taken from a list worked out
/// elsewhere. The resolved are retired first, the one that ended longest
/// ago first, and only as many as are needed. With too few resolved at
/// the bound, nothing is retired and the start is refused: nothing
/// unresolved is cut off.
pub fn make_room(
    earlier: &mut Vec<Earlier>,
    open_cards: impl Fn(&Earlier) -> Vec<TaskId>,
) -> Result<(), &'static str> {
    let excess = (earlier.len() + 1).saturating_sub(EARLIER);
    if excess == 0 {
        return Ok(());
    }
    let mut resolved: Vec<(DateTime<Utc>, usize)> = earlier
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.owes(&open_cards(entry)).nothing())
        .map(|(at, entry)| (entry.ended_at, at))
        .collect();
    if resolved.len() < excess {
        return Err(EARLIER_FULL);
    }
    resolved.sort();
    let retired: BTreeSet<usize> = resolved
        .into_iter()
        .take(excess)
        .map(|(_, at)| at)
        .collect();
    let mut at = 0;
    earlier.retain(|_| {
        let keep = !retired.contains(&at);
        at += 1;
        keep
    });
    Ok(())
}

/// Who holds a card that named an earlier session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// Still that earlier session, and no one else.
    Earlier,
    /// Nobody: it was released.
    Nobody,
    /// Someone else since.
    Another,
}

/// What became of the earlier session a card names, against the run its
/// entry is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    /// Its record shows that run ended, and it has not run since.
    Ended,
    /// It was resumed and is running: it keeps its card.
    Running,
    /// It ran again and ended again since: the entry's reading is of an
    /// earlier run, and what the last one left is unread.
    EndedAgain,
    /// Its record is missing, or cannot show which run it is.
    Unproven,
}

/// A card that names an earlier session, as it stands when its hand-over
/// is about to be committed. Every fact is read under the lock that
/// commits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Card {
    /// It is this project's.
    pub here: bool,
    pub archived: bool,
    /// It is in a lane that ends it: done or cancelled.
    pub closed: bool,
    /// It is in a lane where work is under way, not waiting or blocked.
    pub working: bool,
    pub holder: Holder,
    pub session: Session,
    /// A live lease stands on the card: the whole claim, not only a hold
    /// that lapsed.
    pub leased: bool,
    /// The person settled it for that session's run
    /// ([`Earlier::settled_card`]).
    pub settled: bool,
}

/// Where the earlier session's work on a card is, against the checkout
/// its successor will work in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Work {
    /// Its checkout holds nothing that is nowhere else.
    None,
    /// What it holds is in the checkout the successor is given: the same
    /// folder, on the same branch, at or past its last commit.
    Here,
    /// The person settled what it holds. That is their word, not a
    /// merge: the work may still be where it was, and where that is is
    /// kept for the successor to be told.
    Settled {
        path: Option<String>,
        branch: Option<String>,
    },
    /// It is in another checkout, or in this one on another branch.
    Elsewhere {
        path: String,
        branch: Option<String>,
    },
    /// Its checkout has not been read, could not be, or could not be
    /// counted.
    Unknown { why: String },
}

/// The checkout a successor is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Successor<'a> {
    pub path: &'a str,
    pub branch: Option<&'a str>,
    /// Whether the earlier session's recorded head is in this checkout
    /// (it stands at that commit or past it). `None` where that could
    /// not be told.
    pub has_head: Option<bool>,
}

/// The work of `earlier`, against the checkout a successor is given.
///
/// A successor that stands in that folder, on that branch, holding that
/// commit has the work in front of it, whatever could or could not be
/// counted there: that is asked first. A member that works in the
/// project's shared checkout hands its cards on this way with no
/// settlement asked for.
pub fn work(earlier: &Earlier, successor: Option<Successor<'_>>) -> Work {
    let remains = match &earlier.observed {
        Observed::None => return Work::None,
        Observed::Pending => {
            return Work::Unknown {
                why: "its checkout has not been read yet".into(),
            };
        }
        Observed::Unreadable { .. } if earlier.settled_checkout() => {
            return Work::Settled {
                path: earlier.stood.as_ref().map(|stood| stood.path.clone()),
                branch: earlier
                    .stood
                    .as_ref()
                    .and_then(|stood| stood.branch.clone()),
            };
        }
        Observed::Unreadable { why } => return Work::Unknown { why: why.clone() },
        Observed::Read { remains } => remains,
    };
    let left = remains.left();
    if left == Left::Nothing {
        return Work::None;
    }
    let there = successor.filter(|successor| {
        successor.path == remains.path
            && remains.branch.is_some()
            && remains.branch.as_deref() == successor.branch
    });
    if there.is_some_and(|successor| successor.has_head == Some(true)) {
        return Work::Here;
    }
    if earlier.settled_checkout() {
        return Work::Settled {
            path: Some(remains.path.clone()),
            branch: remains.branch.clone(),
        };
    }
    match left {
        Left::Unknown(why) => Work::Unknown { why },
        _ if there.is_some_and(|successor| successor.has_head.is_none()) => Work::Unknown {
            why: "whether its successor's checkout holds its last commit could not be told".into(),
        },
        _ => Work::Elsewhere {
            path: remains.path.clone(),
            branch: remains.branch.clone(),
        },
    }
}

/// What becomes of a card that names an earlier session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandOver {
    /// It passes to the successor.
    Hand,
    /// It is not the successor's, for good: ended, archived, another
    /// project's, released, or given to someone else since.
    Exclude(String),
    /// It is left where it is and does not hold the start up: it is
    /// blocked or waiting, its holder is running again, or the person
    /// settled it. It becomes a candidate when that changes.
    Leave(String),
    /// It should pass and cannot yet: a lease in the way, a session whose
    /// last run is unread or whose record cannot be read, evidence that
    /// could not be read, or work elsewhere the person has not settled.
    /// Tried again at the next start, and said to the member meanwhile.
    Owe(String),
}

/// What becomes of `card`, whose earlier holder's work is `work`. A card
/// that fails a check is left as it is and named with why; nothing falls
/// back to a name, a role or the newest time.
pub fn hand_over(card: Card, work: &Work) -> HandOver {
    if !card.here {
        return HandOver::Exclude("it is another project's".into());
    }
    if card.archived {
        return HandOver::Exclude("it is archived".into());
    }
    if card.closed {
        return HandOver::Exclude("it is done or cancelled".into());
    }
    match card.holder {
        Holder::Earlier => {}
        Holder::Nobody => {
            return HandOver::Exclude("it was released and has no holder".into());
        }
        Holder::Another => {
            return HandOver::Exclude("it was given to someone else since".into());
        }
    }
    if card.session == Session::Running {
        return HandOver::Leave("its earlier session is running again and keeps it".into());
    }
    if !card.working {
        return HandOver::Leave(
            "it is not in a lane where work is under way; it is handed over when it returns to one"
                .into(),
        );
    }
    // Before the person's settlement is asked: that was of the run the
    // entry is of, and says nothing of a run since.
    if card.session == Session::EndedAgain {
        return HandOver::Owe(
            "its earlier session ran again and ended since, and what that run left has not been read"
                .into(),
        );
    }
    if card.settled {
        return HandOver::Leave(
            "the person settled it for its earlier session; it is not handed on".into(),
        );
    }
    if card.session == Session::Unproven {
        return HandOver::Owe(
            "its earlier session's record is missing or cannot say which run it is".into(),
        );
    }
    if card.leased {
        return HandOver::Owe("a live lease stands on it".into());
    }
    match work {
        Work::None | Work::Here | Work::Settled { .. } => HandOver::Hand,
        Work::Elsewhere { path, branch } => HandOver::Owe(match branch {
            Some(branch) => format!(
                "its earlier session's work is in {path} on {branch}, which is not where its successor works, and is not merged"
            ),
            None => format!(
                "its earlier session's work is in {path}, which is not where its successor works, and is not merged"
            ),
        }),
        Work::Unknown { why } => HandOver::Owe(format!(
            "its earlier session's checkout could not be accounted for: {why}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(clock: &str) -> DateTime<Utc> {
        clock.parse().unwrap()
    }

    const NOON: &str = "2020-01-01T12:00:00Z";
    const LATER: &str = "2020-01-01T13:00:00Z";

    fn run(name: &str) -> RunId {
        RunId::from(name)
    }

    fn card(name: &str) -> TaskId {
        TaskId::from(name.to_owned())
    }

    /// A checkout on `team/writer` at `abc1234` against `main`, counted
    /// and listed.
    fn remains(path: &str, unmerged: u32, uncommitted: bool) -> Remains {
        Remains {
            path: path.into(),
            branch: Some("team/writer".into()),
            head: Some("abc1234".into()),
            target: Some("main".into()),
            merge_base: Some("0000000".into()),
            unmerged: Some(unmerged),
            uncommitted: Some(uncommitted),
            shared_with: Vec::new(),
        }
    }

    /// A run that ended where `remains` is: its record knew that folder,
    /// branch and commit.
    fn ended_at(run_name: &str, remains: &Remains) -> Earlier {
        Earlier::ended(
            AgentId::from("writer-one".to_owned()),
            run(run_name),
            "writer".into(),
            "claude-code".into(),
            at(NOON),
            "exited".into(),
            Some(Stood {
                path: remains.path.clone(),
                branch: remains.branch.clone(),
                head: remains.head.clone(),
            }),
        )
    }

    /// Run one, ended on `team/writer` at `abc1234` in `/work/app`, its
    /// checkout still to be read.
    fn pending() -> Earlier {
        ended_at("run-one", &remains("/work/app", 0, false))
    }

    /// A reading of a checkout standing at the commit it reports.
    fn found(remains: Remains) -> Reading {
        Reading::Remains {
            remains,
            holds: None,
        }
    }

    /// A reading of a checkout that stands past `commit`, holding it.
    fn holding(remains: Remains, commit: &str) -> Reading {
        Reading::Remains {
            remains,
            holds: Some(commit.into()),
        }
    }

    /// Run one, ended where `remains` is and read as `remains`.
    fn read(remains: Remains) -> Earlier {
        let mut entry = ended_at("run-one", &remains);
        assert_eq!(
            entry.observe(&run("run-one"), found(remains), at(NOON)),
            Taken::Recorded
        );
        entry
    }

    fn settles(entry: &Earlier, cards: &[&str], checkout: bool) -> Settlement {
        Settlement {
            by: "person".into(),
            at: at(NOON),
            note: "looked at it".into(),
            run: entry.run.clone(),
            cards: cards.iter().map(|name| card(name)).collect(),
            checkout: checkout.then_some(entry.revision),
        }
    }

    /// The successor is given `path` on `team/writer`, holding the head.
    fn given(path: &str) -> Option<Successor<'_>> {
        Some(Successor {
            path,
            branch: Some("team/writer"),
            has_head: Some(true),
        })
    }

    /// A card that passes every check.
    const SOUND: Card = Card {
        here: true,
        archived: false,
        closed: false,
        working: true,
        holder: Holder::Earlier,
        session: Session::Ended,
        leased: false,
        settled: false,
    };

    /// A checkout nobody read, could read or could count is not a
    /// checkout with nothing in it. A count that could not be taken (a
    /// detached checkout with no target, no merge base) and a status that
    /// failed are unknown, and unknown is owed and not handed to a
    /// successor that works elsewhere. Only both facts taken and both
    /// empty is nothing; known work is work whatever else is unknown.
    #[test]
    fn what_could_not_be_counted_is_not_counted_as_none() {
        assert!(pending().owes_checkout());
        assert!(matches!(
            work(&pending(), given("/work/app")),
            Work::Unknown { .. }
        ));
        let mut unreadable = pending();
        unreadable.observe(
            &run("run-one"),
            Reading::Unreadable {
                why: "the folder is gone".into(),
            },
            at(NOON),
        );
        assert!(unreadable.owes_checkout());

        let detached = Remains {
            branch: None,
            target: None,
            merge_base: None,
            unmerged: None,
            ..remains("/work/app", 0, false)
        };
        let no_merge_base = Remains {
            merge_base: None,
            unmerged: None,
            ..remains("/work/app", 0, false)
        };
        let status_failed = Remains {
            uncommitted: None,
            ..remains("/work/app", 0, false)
        };
        for unknown in [detached, no_merge_base, status_failed] {
            assert!(matches!(unknown.left(), Left::Unknown(_)), "{unknown:?}");
            let entry = read(unknown.clone());
            assert!(entry.owes_checkout(), "{unknown:?}");
            let elsewhere = work(&entry, given("/work/other"));
            assert!(matches!(elsewhere, Work::Unknown { .. }), "{elsewhere:?}");
            assert!(matches!(hand_over(SOUND, &elsewhere), HandOver::Owe(_)));
        }
        // Known work beside an unknown count is work.
        let dirty_uncounted = Remains {
            unmerged: None,
            ..remains("/work/app", 0, true)
        };
        assert_eq!(dirty_uncounted.left(), Left::Work);
        // Counted and listed, and empty: nothing.
        let clean = read(remains("/work/app", 0, false));
        assert!(!clean.owes_checkout());
        assert_eq!(work(&clean, None), Work::None);
        // Its record says it worked in no checkout at all.
        let none = Earlier::ended(
            AgentId::from("writer-one".to_owned()),
            run("run-one"),
            "writer".into(),
            "claude-code".into(),
            at(NOON),
            "exited".into(),
            None,
        );
        assert_eq!(none.observed, Observed::None);
        assert!(!none.owes_checkout());
        assert_eq!(work(&none, None), Work::None);
    }

    /// A member that works in the project's shared checkout on its main
    /// branch, with no worktree, is the ordinary case. That checkout can
    /// be counted (a branch that is its own target has nothing beyond
    /// itself), so clean it owes nothing. And a successor that stands in
    /// that folder, on that branch, holding that commit has the work in
    /// front of it, counted or not: its cards are handed on with no
    /// settlement asked for. Elsewhere, they are owed.
    #[test]
    fn the_shared_checkout_on_its_own_target_hands_its_cards_on() {
        let on_main = |unmerged: Option<u32>, uncommitted: bool| Remains {
            branch: Some("main".into()),
            unmerged,
            uncommitted: Some(uncommitted),
            ..remains("/work/app", 0, false)
        };
        let there = Some(Successor {
            path: "/work/app",
            branch: Some("main"),
            has_head: Some(true),
        });
        let clean = read(on_main(Some(0), false));
        assert!(!clean.owes_checkout());
        assert_eq!(hand_over(SOUND, &work(&clean, there)), HandOver::Hand);
        assert_eq!(
            hand_over(SOUND, &work(&clean, given("/work/other"))),
            HandOver::Hand
        );
        for (name, entry) in [
            ("dirty", read(on_main(Some(0), true))),
            ("a count that failed", read(on_main(None, false))),
        ] {
            assert!(entry.owes_checkout(), "{name}");
            assert_eq!(work(&entry, there), Work::Here, "{name}");
            assert_eq!(hand_over(SOUND, &work(&entry, there)), HandOver::Hand);
            assert!(
                matches!(
                    hand_over(SOUND, &work(&entry, given("/work/other"))),
                    HandOver::Owe(_)
                ),
                "{name}"
            );
        }
    }

    /// The work is where its successor stands only when that is the same
    /// folder, on the same branch, at or past the recorded head. The same
    /// folder switched to another branch is elsewhere; a head the
    /// successor's checkout does not hold is elsewhere; one that could
    /// not be told is unknown.
    #[test]
    fn here_is_the_recorded_branch_and_head_not_a_path() {
        let entry = read(remains("/work/app", 2, false));
        let elsewhere = Work::Elsewhere {
            path: "/work/app".into(),
            branch: Some("team/writer".into()),
        };
        assert_eq!(work(&entry, given("/work/app")), Work::Here);
        // Somebody switched the shared checkout to main since.
        assert_eq!(
            work(
                &entry,
                Some(Successor {
                    path: "/work/app",
                    branch: Some("main"),
                    has_head: Some(false),
                })
            ),
            elsewhere
        );
        // The branch was reset behind the head.
        assert_eq!(
            work(
                &entry,
                Some(Successor {
                    path: "/work/app",
                    branch: Some("team/writer"),
                    has_head: Some(false),
                })
            ),
            elsewhere
        );
        assert!(matches!(
            work(
                &entry,
                Some(Successor {
                    path: "/work/app",
                    branch: Some("team/writer"),
                    has_head: None,
                })
            ),
            Work::Unknown { .. }
        ));
        assert_eq!(work(&entry, given("/work/other")), elsewhere);
        assert_eq!(work(&entry, None), elsewhere);
        match hand_over(SOUND, &elsewhere) {
            HandOver::Owe(why) => assert!(
                why.contains("/work/app on team/writer") && why.contains("not merged"),
                "{why}"
            ),
            other => panic!("{other:?}"),
        }
    }

    /// The first reading is held to where the run stood when it ended.
    /// A session ends on a branch in the shared checkout with two
    /// commits; before anyone looks, somebody switches that folder to
    /// main. The first reading is of main, clean, and it is not what the
    /// run left, and it is not nothing: the entry is unreadable, saying
    /// that the folder moved, owed, and the person's to settle, after
    /// which its card is handed over with where the run stood. So is a
    /// reading of that branch at a commit that does not hold the one the
    /// record knew. A later look that finds the folder where the run
    /// ended is still taken. A reading of another folder is refused.
    /// What the record did not know cannot be held to.
    #[test]
    fn the_first_reading_is_held_to_where_the_run_ended() {
        let one = run("run-one");
        let switched = Remains {
            branch: Some("main".into()),
            head: Some("fff0000".into()),
            ..remains("/work/app", 0, false)
        };
        let reset = Remains {
            head: Some("fff0000".into()),
            ..remains("/work/app", 0, false)
        };
        let moved = Observed::Unreadable {
            why: MOVED_SINCE_IT_ENDED.into(),
        };
        let elsewhere = [
            found(switched.clone()),
            found(reset.clone()),
            // It holds some other commit, not the one the record knew.
            holding(reset, "0123456"),
        ];
        for reading in elsewhere {
            let mut entry = pending();
            assert_eq!(
                entry.observe(&one, reading.clone(), at(NOON)),
                Taken::Recorded,
                "{reading:?}"
            );
            assert_eq!(entry.observed, moved);
            assert!(entry.owes_checkout());
            assert_eq!(
                work(&entry, given("/work/other")),
                Work::Unknown {
                    why: MOVED_SINCE_IT_ENDED.into()
                }
            );
        }
        // Found moved again: no new evidence, so a settlement of it
        // stands. Settled, its card is handed over, with where the run
        // stood.
        let mut entry = pending();
        entry.observe(&one, found(switched.clone()), at(NOON));
        entry.settle(settles(&entry, &[], true), &[]).unwrap();
        assert_eq!(entry.observe(&one, found(switched), at(LATER)), Taken::Same);
        assert!(!entry.owes_checkout());
        let settled = work(&entry, given("/work/other"));
        assert_eq!(
            settled,
            Work::Settled {
                path: Some("/work/app".into()),
                branch: Some("team/writer".into())
            }
        );
        assert_eq!(hand_over(SOUND, &settled), HandOver::Hand);
        // Switched back: where the run ended is read after all, and that
        // is new evidence, which the settlement of "moved" did not see.
        assert_eq!(
            entry.observe(&one, found(remains("/work/app", 2, false)), at(LATER)),
            Taken::Recorded
        );
        assert!(entry.owes_checkout());
        // Another folder is no reading of its checkout at all, before a
        // reading and after one that could not read it.
        let mut entry = pending();
        assert_eq!(
            entry.observe(&one, found(remains("/work/other", 0, false)), at(NOON)),
            Taken::Refused(READING_OF_ANOTHER_FOLDER)
        );
        assert_eq!(entry.observed, Observed::Pending);
        entry.observe(
            &one,
            Reading::Unreadable {
                why: "the folder was locked".into(),
            },
            at(NOON),
        );
        assert_eq!(
            entry.observe(&one, found(remains("/work/other", 0, false)), at(LATER)),
            Taken::Refused(READING_OF_ANOTHER_FOLDER)
        );
        // Why it cannot be read is kept up to date at the same revision.
        let revision = entry.revision;
        assert_eq!(
            entry.observe(
                &one,
                Reading::Unreadable {
                    why: "the folder is gone".into()
                },
                at(LATER)
            ),
            Taken::Same
        );
        assert_eq!(
            entry.observed,
            Observed::Unreadable {
                why: "the folder is gone".into()
            }
        );
        assert_eq!(entry.revision, revision);
        // That branch, past the commit the record knew (the record's
        // last look was before the run's last commit): taken, and the
        // commit that was read is the subject from here.
        let mut entry = pending();
        let past = Remains {
            head: Some("def5678".into()),
            ..remains("/work/app", 2, false)
        };
        assert_eq!(
            entry.observe(&one, holding(past.clone(), "abc1234"), at(NOON)),
            Taken::Recorded
        );
        assert_eq!(entry.observed, Observed::Read { remains: past });
        // A record that knew no branch or commit holds the reading to
        // the folder alone.
        let mut bare = Earlier::ended(
            AgentId::from("writer-one".to_owned()),
            one.clone(),
            "writer".into(),
            "claude-code".into(),
            at(NOON),
            "exited".into(),
            Some(Stood {
                path: "/work/app".into(),
                branch: None,
                head: None,
            }),
        );
        assert_eq!(
            bare.observe(&one, found(remains("/work/app", 1, false)), at(NOON)),
            Taken::Recorded
        );
    }

    /// Once read, the recorded commit is the subject, and nothing that
    /// speaks of another commit, of less, or of an earlier moment
    /// changes what is recorded of it. The branch reset or made again
    /// elsewhere under the same name; a reading made before the one that
    /// stands; a commit said to be merged that is not this one, or with
    /// no target recorded, or into a branch that is not its target; a
    /// look that finds no checkout after one that could not read it. Its
    /// own commit known to be in its target clears the commits, and not
    /// what was uncommitted.
    #[test]
    fn once_read_the_recorded_commit_is_the_subject() {
        let one = run("run-one");
        let mut entry = read(remains("/work/app", 2, true));
        let revision = entry.revision;
        // The branch reset to main, or deleted and made again there.
        let reset = Remains {
            head: Some("fff0000".into()),
            ..remains("/work/app", 0, false)
        };
        assert_eq!(
            entry.observe(&one, found(reset), at(LATER)),
            Taken::Refused(READING_OF_ANOTHER_COMMIT)
        );
        // The folder on another branch; another folder.
        let switched = Remains {
            branch: Some("main".into()),
            ..remains("/work/app", 0, false)
        };
        for other in [switched, remains("/work/other", 0, false)] {
            assert_eq!(
                entry.observe(&one, found(other), at(LATER)),
                Taken::Refused(READING_OF_ANOTHER_COMMIT)
            );
        }
        for less in [
            Reading::None,
            Reading::Unreadable {
                why: "the folder is gone".into(),
            },
        ] {
            assert_eq!(
                entry.observe(&one, less, at(LATER)),
                Taken::Refused(READING_FOUND_LESS)
            );
        }
        assert_eq!(
            entry.observe(
                &run("run-two"),
                Reading::HeadMerged {
                    head: "abc1234".into(),
                    target: "main".into(),
                },
                at(LATER)
            ),
            Taken::Refused(READING_OF_ANOTHER_RUN)
        );
        // Another commit said to be merged.
        assert_eq!(
            entry.observe(
                &one,
                Reading::HeadMerged {
                    head: "fff0000".into(),
                    target: "main".into(),
                },
                at(LATER)
            ),
            Taken::Refused(MERGED_ANOTHER_COMMIT)
        );
        // Its own commit, said to be in a branch that is not its target.
        assert_eq!(
            entry.observe(
                &one,
                Reading::HeadMerged {
                    head: "abc1234".into(),
                    target: "release".into(),
                },
                at(LATER)
            ),
            Taken::Refused(MERGED_INTO_ANOTHER_TARGET)
        );
        assert!(entry.owes_checkout());
        assert_eq!(entry.revision, revision, "nothing was recorded");
        // Its own commit is in its target now: the commits are cleared,
        // the uncommitted changes are as they were recorded.
        let merged = Reading::HeadMerged {
            head: "abc1234".into(),
            target: "main".into(),
        };
        assert_eq!(
            entry.observe(&one, merged.clone(), at(LATER)),
            Taken::Recorded
        );
        assert_eq!(entry.revision, revision + 1);
        assert!(entry.owes_checkout(), "what was uncommitted is still owed");
        // Without uncommitted changes, a merged head leaves nothing.
        let mut committed = read(remains("/work/app", 2, false));
        assert_eq!(
            committed.observe(&one, merged.clone(), at(LATER)),
            Taken::Recorded
        );
        assert!(!committed.owes_checkout());
        assert_eq!(
            committed.observe(&one, merged.clone(), at(LATER)),
            Taken::Same
        );
        // With no target recorded, nothing says what it was merged into.
        let mut detached = read(Remains {
            target: None,
            merge_base: None,
            unmerged: None,
            ..remains("/work/app", 0, false)
        });
        assert_eq!(
            detached.observe(&one, merged.clone(), at(LATER)),
            Taken::Refused(NO_TARGET_RECORDED)
        );
        // A reading made before the one that stands does not replace it.
        let mut entry = read(remains("/work/app", 1, false));
        assert_eq!(
            entry.observe(&one, found(remains("/work/app", 2, false)), at(LATER)),
            Taken::Recorded
        );
        assert_eq!(
            entry.observe(&one, found(remains("/work/app", 0, false)), at(NOON)),
            Taken::Refused(READING_OLDER)
        );
        assert!(entry.owes_checkout());
        // The same commit read again, later, does replace: its target
        // has caught up with it.
        assert_eq!(
            entry.observe(&one, found(remains("/work/app", 0, false)), at(LATER)),
            Taken::Recorded
        );
        assert!(!entry.owes_checkout());
        // Nothing recorded: nothing to call merged. A look that found no
        // checkout is taken from pending, and not after one that could
        // not read it.
        assert_eq!(
            pending().observe(&one, merged, at(NOON)),
            Taken::Refused(NOTHING_RECORDED_TO_MERGE)
        );
        let mut none = pending();
        assert_eq!(none.observe(&one, Reading::None, at(NOON)), Taken::Recorded);
        assert_eq!(
            none.observe(&one, found(remains("/work/app", 1, false)), at(LATER)),
            Taken::Refused(NO_CHECKOUT)
        );
        let mut unreadable = pending();
        unreadable.observe(
            &one,
            Reading::Unreadable {
                why: "the folder was locked".into(),
            },
            at(NOON),
        );
        assert_eq!(
            unreadable.observe(&one, Reading::None, at(LATER)),
            Taken::Refused(READING_FOUND_LESS)
        );
        assert!(unreadable.owes_checkout());
    }

    /// A later look at a checkout that still holds the recorded commit
    /// can clear what was recorded and can add nothing to it. In the
    /// project's shared checkout on its target the uncommitted changes
    /// are the whole checkout's: an entry read dirty there is resolved
    /// once the tree is found clean, though somebody committed in
    /// between, so a member working there does not fill its seat with
    /// entries only the person could clear. On a shared branch another
    /// session's commits and changes add nothing to a clean entry. What
    /// the person settled still covers what is left after a clearing. A
    /// checkout that does not hold the recorded commit clears nothing.
    #[test]
    fn a_later_commit_that_holds_the_recorded_one_clears_and_never_adds() {
        let one = run("run-one");
        let on_main = |head: &str, uncommitted: bool| Remains {
            branch: Some("main".into()),
            head: Some(head.into()),
            ..remains("/work/app", 0, uncommitted)
        };
        // Dirty on main; another session commits; the tree is clean.
        let mut entry = read(on_main("abc1234", true));
        assert!(entry.owes_checkout());
        assert_eq!(
            entry.observe(
                &one,
                holding(on_main("def5678", true), "abc1234"),
                at(LATER)
            ),
            Taken::Refused(READING_OF_ANOTHER_COMMIT),
            "still dirty: nothing is cleared and nothing added"
        );
        assert_eq!(
            entry.observe(
                &one,
                holding(on_main("def5678", false), "abc1234"),
                at(LATER)
            ),
            Taken::Recorded
        );
        assert!(!entry.owes_checkout());
        assert_eq!(
            entry.observed,
            Observed::Read {
                remains: on_main("abc1234", false)
            },
            "the subject is still the commit that was read"
        );
        assert_eq!(work(&entry, given("/work/other")), Work::None);
        // On a shared feature branch: another's commit and another's
        // changes add nothing to a clean entry.
        let mut clean = read(remains("/work/app", 0, false));
        let theirs = Remains {
            head: Some("def5678".into()),
            ..remains("/work/app", 1, true)
        };
        assert_eq!(
            clean.observe(&one, holding(theirs, "abc1234"), at(LATER)),
            Taken::Refused(READING_OF_ANOTHER_COMMIT)
        );
        assert!(!clean.owes_checkout());
        // Two commits and changes, settled as they were read. The changes
        // are found gone at a later commit that counts three: the changes
        // are cleared, the commits stay as recorded, and the settlement,
        // which covered more, still covers it.
        let mut settled = read(remains("/work/app", 2, true));
        settled.settle(settles(&settled, &[], true), &[]).unwrap();
        let revision = settled.revision;
        let committed = Remains {
            head: Some("def5678".into()),
            ..remains("/work/app", 3, false)
        };
        assert_eq!(
            settled.observe(&one, holding(committed, "abc1234"), at(LATER)),
            Taken::Recorded
        );
        assert_eq!(
            settled.observed,
            Observed::Read {
                remains: remains("/work/app", 2, false)
            }
        );
        assert_eq!(settled.revision, revision + 1);
        assert!(settled.settled_checkout());
        // The branch found merged clears the commits too, and the
        // settlement covers that as well.
        let merged = Remains {
            head: Some("fed9876".into()),
            ..remains("/work/app", 0, false)
        };
        assert_eq!(
            settled.observe(&one, holding(merged, "abc1234"), at(LATER)),
            Taken::Recorded
        );
        assert!(settled.settled_checkout());
        assert!(!settled.owes_checkout());
        // More found at the recorded commit itself is new evidence, and
        // no earlier settlement covers it.
        assert_eq!(
            settled.observe(&one, found(remains("/work/app", 0, true)), at(LATER)),
            Taken::Recorded
        );
        assert!(!settled.settled_checkout());
        assert!(settled.owes_checkout());
        // A count against another target clears no commits.
        let mut entry = read(remains("/work/app", 2, false));
        let other_target = Remains {
            head: Some("def5678".into()),
            target: Some("release".into()),
            ..remains("/work/app", 0, false)
        };
        assert_eq!(
            entry.observe(&one, holding(other_target, "abc1234"), at(LATER)),
            Taken::Refused(READING_OF_ANOTHER_COMMIT)
        );
        // A checkout that does not hold the recorded commit (the branch
        // was reset) clears nothing, whatever it shows.
        let reset = Remains {
            head: Some("fff0000".into()),
            ..remains("/work/app", 0, false)
        };
        for reading in [found(reset.clone()), holding(reset, "0123456")] {
            assert_eq!(
                entry.observe(&one, reading, at(LATER)),
                Taken::Refused(READING_OF_ANOTHER_COMMIT)
            );
        }
        assert!(entry.owes_checkout());
    }

    /// Who shares a checkout is company, not work, and so are the commits
    /// another session adds to a shared branch. Neither makes new
    /// evidence of this run's work: a clean entry does not come to owe
    /// someone else's commits, and the person's settlement is not voided
    /// by them. A settled checkout hands its card over and still says
    /// where the work is.
    #[test]
    fn the_company_in_a_checkout_is_not_its_work() {
        let one = run("run-one");
        let mut entry = read(remains("/work/app", 2, false));
        entry.settle(settles(&entry, &[], true), &[]).unwrap();
        let revision = entry.revision;
        let shared = Remains {
            shared_with: vec![AgentId::from("reviewer-one".to_owned())],
            ..remains("/work/app", 2, false)
        };
        assert_eq!(
            entry.observe(&one, found(shared.clone()), at(LATER)),
            Taken::Same
        );
        assert_eq!(entry.observed, Observed::Read { remains: shared });
        assert_eq!(entry.read_at, Some(at(LATER)));
        // The other session commits on the shared branch.
        let moved = Remains {
            head: Some("def5678".into()),
            ..remains("/work/app", 3, false)
        };
        assert_eq!(
            entry.observe(&one, found(moved.clone()), at(LATER)),
            Taken::Refused(READING_OF_ANOTHER_COMMIT)
        );
        assert_eq!(entry.revision, revision);
        assert!(entry.settled_checkout());
        let mut clean = read(remains("/work/app", 0, false));
        clean.observe(&one, found(moved), at(LATER));
        assert!(
            !clean.owes_checkout(),
            "another's commits are not this run's"
        );
        // Settled: handed over, and where the work was is kept.
        let found = work(&entry, given("/work/other"));
        assert_eq!(
            found,
            Work::Settled {
                path: Some("/work/app".into()),
                branch: Some("team/writer".into())
            }
        );
        assert_eq!(hand_over(SOUND, &found), HandOver::Hand);
        // A checkout that could not be read, settled, still says where
        // the run stood.
        let mut unreadable = pending();
        unreadable.observe(
            &one,
            Reading::Unreadable {
                why: "the folder is gone".into(),
            },
            at(NOON),
        );
        unreadable
            .settle(settles(&unreadable, &[], true), &[])
            .unwrap();
        assert_eq!(
            work(&unreadable, None),
            Work::Settled {
                path: Some("/work/app".into()),
                branch: Some("team/writer".into())
            }
        );
    }

    /// A settlement of cards names them, and clears those and no others.
    /// It can name only cards that are owed: one that never named the
    /// session is refused, or it would be cleared before it ever was. A
    /// card that comes to name the session later (reopened) is owed
    /// though an older settlement stands, so the entry is not resolved
    /// and is not retired.
    #[test]
    fn a_settlement_of_cards_clears_the_cards_it_names() {
        let open = [card("task-x")];
        let mut entry = read(remains("/work/app", 0, false));
        assert_eq!(
            entry.settle(settles(&entry, &["task-x", "task-z"], false), &open),
            Err(SETTLES_A_CARD_NOT_ITS)
        );
        entry
            .settle(settles(&entry, &["task-x"], false), &open)
            .unwrap();
        assert!(entry.settled_card(&card("task-x")));
        assert!(entry.owes(&open).nothing());
        // Y is reopened and names it.
        let owed = entry.owes(&[card("task-x"), card("task-y")]);
        assert_eq!(owed.cards, [card("task-y")]);
        assert!(!owed.nothing());
        // So at the bound it is not the one retired.
        let mut earlier: Vec<Earlier> = (0..EARLIER).map(|_| entry.clone()).collect();
        assert_eq!(
            make_room(&mut earlier, |_| vec![card("task-x"), card("task-y")]),
            Err(EARLIER_FULL)
        );
        assert_eq!(earlier.len(), EARLIER);
        // A settlement that names nothing is not one.
        assert_eq!(
            entry.settle(settles(&entry, &[], false), &open),
            Err(SETTLES_NOTHING)
        );
    }

    /// A settlement is of one run, and of the checkout as it was read at
    /// one revision. A checkout not yet read cannot be settled; one that
    /// could not be read can. Evidence read since is newer than the
    /// settlement. Each settlement is kept: the checkout today and the
    /// cards tomorrow are two, with their notes and times.
    #[test]
    fn a_settlement_is_of_one_run_and_one_reading() {
        let open = [card("task-x")];
        // Pending cannot be settled; unreadable can.
        let mut entry = pending();
        assert_eq!(
            entry.settle(settles(&entry, &[], true), &open),
            Err(NOTHING_READ_YET)
        );
        entry.observe(
            &run("run-one"),
            Reading::Unreadable {
                why: "the folder is gone".into(),
            },
            at(NOON),
        );
        let stale = settles(&entry, &[], true);
        entry.settle(stale.clone(), &open).unwrap();
        assert!(!entry.owes_checkout());
        // Read since: the settlement is of what was known before.
        entry.observe(
            &run("run-one"),
            found(remains("/work/app", 1, false)),
            at(LATER),
        );
        assert!(entry.owes_checkout());
        assert_eq!(entry.settle(stale, &open), Err(SETTLES_OLDER_EVIDENCE));
        // The checkout today, the cards tomorrow: both stand.
        let mut entry = read(remains("/work/app", 2, false));
        entry.settle(settles(&entry, &[], true), &open).unwrap();
        let mut tomorrow = settles(&entry, &["task-x"], false);
        tomorrow.at = at("2020-01-02T12:00:00Z");
        tomorrow.note = "the card is covered elsewhere".into();
        entry.settle(tomorrow, &open).unwrap();
        assert_eq!(entry.settled.len(), 2);
        assert!(entry.settled_checkout() && entry.settled_card(&card("task-x")));
        assert!(entry.owes(&open).nothing());
    }

    /// One entry is one run. A session bound again and ended again is a
    /// second entry, and the first stays with what it owes: run one's
    /// two commits are owed after run two reads clean, a settlement
    /// composed against one does not fit the other though their
    /// revisions are the same number, and at the bound it is run two's
    /// entry that is retired.
    #[test]
    fn a_second_run_is_a_second_entry_and_the_first_stays() {
        let first = read(remains("/work/app", 2, false));
        let on_y = Remains {
            branch: Some("feature/y".into()),
            head: Some("999aaaa".into()),
            ..remains("/work/app", 0, false)
        };
        let mut second = ended_at("run-two", &on_y);
        second.ended_at = at("2020-01-02T12:00:00Z");
        assert_eq!(
            second.observe(&run("run-two"), found(on_y.clone()), at(LATER)),
            Taken::Recorded
        );
        assert_eq!(first.agent, second.agent);
        assert_eq!(first.revision, second.revision);
        assert!(first.owes_checkout(), "run one's work is still owed");
        assert!(!second.owes_checkout());
        // Neither run's reading or settlement speaks for the other.
        let mut first = first;
        assert_eq!(
            first.observe(&run("run-two"), found(on_y), at(LATER)),
            Taken::Refused(READING_OF_ANOTHER_RUN)
        );
        assert_eq!(
            second.settle(settles(&first, &[], true), &[]),
            Err(SETTLES_ANOTHER_RUN)
        );
        assert_eq!(
            first.settle(settles(&second, &[], true), &[]),
            Err(SETTLES_ANOTHER_RUN)
        );
        // At the bound, the resolved run goes and the owing one stays.
        let mut earlier: Vec<Earlier> = (0..EARLIER - 1).map(|_| first.clone()).collect();
        earlier.push(second);
        assert_eq!(make_room(&mut earlier, |_| Vec::new()), Ok(()));
        assert_eq!(earlier.len(), EARLIER - 1);
        assert!(earlier.iter().all(|entry| entry.run == run("run-one")));
    }

    /// Room is made by asking each entry what it owes, here, and retiring
    /// the resolved ones that ended longest ago, whatever order the list
    /// is in. With too few resolved nothing is retired and the start is
    /// refused: nothing unresolved is cut off for want of room.
    #[test]
    fn nothing_unresolved_is_cut_off_for_want_of_room() {
        let entry = |name: &str, day: u32, unmerged: u32| {
            let mut entry = read(remains("/work/app", unmerged, false));
            entry.name = name.into();
            entry.ended_at = at(&format!("2020-01-{day:02}T12:00:00Z"));
            entry
        };
        // Below the bound: nothing to do.
        let mut few = vec![entry("a", 1, 0)];
        assert_eq!(make_room(&mut few, |_| Vec::new()), Ok(()));
        assert_eq!(few.len(), 1);
        // At the bound: the resolved one that ended longest ago goes,
        // though it is not first in the list.
        let mut full: Vec<Earlier> = (0..EARLIER - 2)
            .map(|at| entry(&format!("owing-{at}"), 10, 1))
            .collect();
        full.insert(3, entry("resolved-new", 9, 0));
        full.push(entry("resolved-old", 2, 0));
        assert_eq!(full.len(), EARLIER);
        assert_eq!(make_room(&mut full, |_| Vec::new()), Ok(()));
        assert_eq!(full.len(), EARLIER - 1);
        assert!(full.iter().all(|entry| entry.name != "resolved-old"));
        assert!(full.iter().any(|entry| entry.name == "resolved-new"));
        // An entry resolved but for a card that still names it is not
        // resolved.
        full.push(entry("owing-more", 11, 1));
        assert_eq!(
            make_room(&mut full, |entry| {
                if entry.name == "resolved-new" {
                    vec![card("task-y")]
                } else {
                    Vec::new()
                }
            }),
            Err(EARLIER_FULL)
        );
        assert_eq!(full.len(), EARLIER);
        assert!(EARLIER_FULL.contains("agentdocker team settle"));
        // Past the bound (an ending cannot be refused), as many go as
        // are needed and there are.
        let mut over: Vec<Earlier> = (0..EARLIER + 1)
            .map(|at| entry(&format!("resolved-{at}"), 1 + at as u32, 0))
            .collect();
        assert_eq!(make_room(&mut over, |_| Vec::new()), Ok(()));
        assert_eq!(over.len(), EARLIER - 1);
        assert_eq!(over[0].name, "resolved-2", "the two oldest went");
    }

    /// A card passes to the successor only when every check holds, and
    /// each check that fails says what it is. What excludes a card for
    /// good is said before what only leaves it, and that before what is
    /// owed; a card outside a working lane is left before anything is
    /// asked of its session; and a session that ran again since is asked
    /// about before the person's settlement, which was of the run before.
    #[test]
    fn a_card_passes_only_when_every_check_holds() {
        assert_eq!(hand_over(SOUND, &Work::None), HandOver::Hand);
        assert_eq!(hand_over(SOUND, &Work::Here), HandOver::Hand);
        let excluded = [
            (
                Card {
                    here: false,
                    ..SOUND
                },
                "another project's",
            ),
            (
                Card {
                    archived: true,
                    ..SOUND
                },
                "archived",
            ),
            (
                Card {
                    closed: true,
                    ..SOUND
                },
                "done or cancelled",
            ),
            (
                Card {
                    holder: Holder::Nobody,
                    ..SOUND
                },
                "released and has no holder",
            ),
            (
                Card {
                    holder: Holder::Another,
                    ..SOUND
                },
                "given to someone else",
            ),
        ];
        for (card, word) in excluded {
            match hand_over(card, &Work::None) {
                HandOver::Exclude(why) => assert!(why.contains(word), "{why}"),
                other => panic!("{word}: {other:?}"),
            }
        }
        let left = [
            (
                Card {
                    session: Session::Running,
                    ..SOUND
                },
                "running again",
            ),
            (
                Card {
                    settled: true,
                    ..SOUND
                },
                "the person settled it",
            ),
            (
                Card {
                    working: false,
                    ..SOUND
                },
                "not in a lane where work is under way",
            ),
            // Settled, and its record removed since: the settlement
            // stands.
            (
                Card {
                    settled: true,
                    session: Session::Unproven,
                    ..SOUND
                },
                "the person settled it",
            ),
            // Outside a working lane it is nobody's to carry on, whatever
            // became of its session.
            (
                Card {
                    working: false,
                    session: Session::Unproven,
                    ..SOUND
                },
                "not in a lane where work is under way",
            ),
            (
                Card {
                    working: false,
                    session: Session::EndedAgain,
                    ..SOUND
                },
                "not in a lane where work is under way",
            ),
        ];
        for (card, word) in left {
            match hand_over(card, &Work::None) {
                HandOver::Leave(why) => assert!(why.contains(word), "{why}"),
                other => panic!("{word}: {other:?}"),
            }
        }
        let owed = [
            (
                Card {
                    session: Session::EndedAgain,
                    ..SOUND
                },
                "ran again and ended since",
            ),
            // Settled for run one; the session was resumed, worked on it
            // and ended: the settlement says nothing of that run.
            (
                Card {
                    settled: true,
                    session: Session::EndedAgain,
                    ..SOUND
                },
                "ran again and ended since",
            ),
            (
                Card {
                    session: Session::Unproven,
                    ..SOUND
                },
                "record is missing",
            ),
            (
                Card {
                    leased: true,
                    ..SOUND
                },
                "a live lease",
            ),
        ];
        for (card, word) in owed {
            match hand_over(card, &Work::None) {
                HandOver::Owe(why) => assert!(why.contains(word), "{why}"),
                other => panic!("{word}: {other:?}"),
            }
        }
        match hand_over(
            SOUND,
            &Work::Unknown {
                why: "the folder is gone".into(),
            },
        ) {
            HandOver::Owe(why) => assert!(why.ends_with("the folder is gone"), "{why}"),
            other => panic!("{other:?}"),
        }
        // Excluded before anything else: a closed card under a lease.
        assert!(matches!(
            hand_over(
                Card {
                    closed: true,
                    leased: true,
                    working: false,
                    session: Session::Unproven,
                    ..SOUND
                },
                &Work::None
            ),
            HandOver::Exclude(_)
        ));
    }

    /// An entry as stored: what is unset is not written, an unknown count
    /// is absent and not zero, and each state of the checkout has its
    /// word.
    #[test]
    fn an_earlier_session_is_stored_and_read_back() {
        let open = [card("task-x")];
        let mut entry = read(remains("/work/app", 2, true));
        entry
            .settle(settles(&entry, &["task-x"], true), &open)
            .unwrap();
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            serde_json::from_value::<Earlier>(json.clone()).unwrap(),
            entry
        );
        assert_eq!(json["run"], "run-one");
        assert_eq!(json["stood"]["branch"], "team/writer");
        assert_eq!(json["observed"]["state"], "read");
        assert_eq!(json["observed"]["remains"]["unmerged"], 2);
        assert!(json["observed"]["remains"].get("shared_with").is_none());
        assert_eq!(json["settled"][0]["cards"], serde_json::json!(["task-x"]));
        assert_eq!(json["settled"][0]["checkout"], entry.revision);
        let uncounted = read(Remains {
            unmerged: None,
            uncommitted: None,
            ..remains("/work/app", 0, false)
        });
        let json = serde_json::to_value(&uncounted).unwrap();
        assert!(json["observed"]["remains"].get("unmerged").is_none());
        assert!(json["observed"]["remains"].get("uncommitted").is_none());
        assert_eq!(serde_json::from_value::<Earlier>(json).unwrap(), uncounted);
        for (observed, word) in [
            (Observed::Pending, "pending"),
            (Observed::None, "none"),
            (
                Observed::Unreadable {
                    why: "the folder is gone".into(),
                },
                "unreadable",
            ),
        ] {
            assert_eq!(serde_json::to_value(&observed).unwrap()["state"], word);
        }
        let bare = serde_json::to_value(pending()).unwrap();
        assert!(bare.get("settled").is_none() && bare.get("read_at").is_none());
    }
}
