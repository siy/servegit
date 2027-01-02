//! `sg backup --keep-in`: archives of the server in a folder, on a machine that is another one than the server's.
//! A timer calls it. The name of an archive is its moment in UTC; what has another name is not ours and stays.

use crate::{tips_line, CliErr, Client, Saved};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::TryLockError;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY: i64 = 86_400;
/// Held by the call which writes into the folder; the system frees it when that program ends.
const LOCK: &str = ".servegit-lock";
/// Beside the archives: the newest one's name, the server's fingerprint of it, when a pass last found it current, and the
/// size and SHA-256 of what was written.
const NOTE: &str = ".servegit-newest";

pub struct Keep {
    pub folder: PathBuf,
    /// No archive while the fingerprint stays, unless the newest is this old. Without: one at each call.
    pub at_least_every: Option<Duration>,
    pub last: usize,
    pub days: i64,
    pub verify: bool,
}

#[derive(Serialize)]
pub struct Kept {
    pub newest: PathBuf,
    pub age_secs: i64,
    pub bytes: u64,
    pub kept: usize,
    /// How long ago the server last said that nothing has landed since the newest archive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed_secs: Option<i64>,
    /// This call made none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unchanged: Option<String>,
    /// Why the newest archive cannot be counted on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
}

impl Kept {
    pub fn text(&self) -> String {
        let mut text = format!("{}, {} min old, {} bytes; kept: {}", self.newest.display(), self.age_secs / 60, self.bytes, self.kept);
        if let Some(secs) = self.confirmed_secs {
            text += &format!("; nothing had landed {} min ago", secs / 60);
        }
        match &self.unchanged {
            Some(tips) => format!("nothing has landed, no archive made: {}\n{text}", tips_line(tips)),
            None => text,
        }
    }
}

pub async fn keep(client: &Client, how: Keep) -> Result<Kept, CliErr> {
    let failed = |e: std::io::Error| CliErr::generic(format!("{}: {e}", how.folder.display()));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&how.folder).map_err(failed)?;
    // Two calls in one second would name their archives alike, and the note of one could end beside the other's.
    let lock = std::fs::File::options().create(true).truncate(false).write(true).open(how.folder.join(LOCK)).map_err(failed)?;
    lock.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => CliErr::generic(format!("{}: another backup writes into this folder", how.folder.display())),
        TryLockError::Error(e) => failed(e),
    })?;
    let now = now();
    for file in files(&how.folder).map_err(failed)? {
        let left = file.file_name().is_some_and(|name| name.to_string_lossy().starts_with("coming-"));
        let old = || file.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age > Duration::from_secs(DAY as u64)));
        if left && old() {
            let _ = std::fs::remove_file(&file); // of one that was killed
        }
    }
    let coming = how.folder.join(format!("coming-{}.tar", std::process::id()));
    // Only a note about the newest archive is sent: one removed by hand is made again.
    let newest = moments(&how.folder).map_err(failed)?.last().copied();
    let fault = newest.map(|at| fault(&how.folder, &name_of(at), how.verify)).transpose().map_err(failed)?.flatten();
    let note = match Note::read(&how.folder) {
        Noted::Whole(note) if fault.is_none() => Some(note),
        _ => None,
    };
    let known = how.at_least_every.and_then(|every| {
        // Dated ahead of the clock is no age at all.
        let young = |at: &i64| (0..every.as_secs() as i64).contains(&(now - at));
        note.filter(|note| note.fingerprint != NONE && newest.filter(young).is_some_and(|at| note.archive == name_of(at)))
    });
    let fingerprint = match client.save("/api/v1/backup", &coming, known.as_ref().map(|n| n.fingerprint.as_str())).await? {
        Saved::Unchanged { tips, .. } => {
            if let Some(note) = known {
                Note { passed: now, ..note }.write(&how.folder).map_err(failed)?;
            }
            return Ok(Kept { unchanged: Some(tips), ..state(&how.folder, false)? });
        }
        Saved::Archive { fingerprint, .. } => fingerprint,
    };
    if how.verify {
        let looked = Command::new("servegitd").args(["backup", "verify", "--archive"]).arg(&coming).output();
        let refused = match looked {
            Ok(out) if out.status.success() => None,
            Ok(out) => Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
            Err(e) => Some(format!("servegitd: {e}; --verify needs that program here")),
        };
        if let Some(refused) = refused {
            let _ = std::fs::remove_file(&coming);
            return Err(CliErr::generic(format!("the new archive is not kept, the older ones are: {refused}")));
        }
    }
    let (bytes, sha256) = size_and_sum(&coming).map_err(failed)?;
    std::fs::rename(&coming, how.folder.join(name_of(now))).map_err(failed)?;
    // An older server gives no fingerprint.
    let fingerprint = fingerprint.unwrap_or_else(|| NONE.into());
    Note { archive: name_of(now), fingerprint, passed: 0, bytes, sha256 }.write(&how.folder).map_err(failed)?;
    // A damaged one gets a name which is not ours: it takes no place of a good one, and stays to be looked at.
    if let (Some(Fault::Damaged(why)), Some(at)) = (fault, newest.filter(|at| *at != now)) {
        let was = how.folder.join(name_of(at));
        std::fs::rename(&was, how.folder.join(format!("{}.damaged", name_of(at)))).map_err(failed)?;
        eprintln!("{why}. A new archive is made, that one is now {}.damaged", was.display());
    }
    // The one just made stays, even below others which are dated ahead of the clock.
    for moment in too_many(moments(&how.folder).map_err(failed)?, how.last, how.days, now).into_iter().filter(|at| *at != now) {
        std::fs::remove_file(how.folder.join(name_of(moment))).map_err(failed)?;
    }
    state(&how.folder, false)
}

/// In the note: the server gave no fingerprint.
const NONE: &str = "-";

enum Fault {
    /// The file is not what was written.
    Damaged(String),
    /// The note does not say what was written.
    NoteIncomplete(String),
}

impl Fault {
    fn why(&self) -> &str {
        match self {
            Fault::Damaged(why) | Fault::NoteIncomplete(why) => why,
        }
    }
}

/// What is wrong with the newest archive, as far as the note about it tells: by its size, and with `read_it` by its
/// content too. A folder without a note, or with one about another file, tells nothing.
fn fault(folder: &Path, newest: &str, read_it: bool) -> std::io::Result<Option<Fault>> {
    let path = folder.join(newest);
    let note = match Note::read(folder) {
        Noted::Whole(note) if note.archive == newest => note,
        Noted::Incomplete => {
            let why = format!("{NOTE} is not complete, so nothing says what {} should be", path.display());
            return Ok(Some(Fault::NoteIncomplete(why)));
        }
        _ => return Ok(None),
    };
    let bytes = path.metadata()?.len();
    if bytes != note.bytes {
        return Ok(Some(Fault::Damaged(format!("{} has {bytes} bytes, {} were written", path.display(), note.bytes))));
    }
    if read_it && size_and_sum(&path)?.1 != note.sha256 {
        return Ok(Some(Fault::Damaged(format!("{} does not hold what was written", path.display()))));
    }
    Ok(None)
}

fn size_and_sum(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let (mut sum, mut bytes, mut chunk) = (Sha256::new(), 0, vec![0; 64 * 1024]);
    loop {
        match std::io::Read::read(&mut file, &mut chunk)? {
            0 => break,
            read => {
                sum.update(&chunk[..read]);
                bytes += read as u64;
            }
        }
    }
    Ok((bytes, sum.finalize().iter().map(|byte| format!("{byte:02x}")).collect()))
}

enum Noted {
    No,
    Incomplete,
    Whole(Note),
}

struct Note {
    archive: String,
    fingerprint: String,
    /// 0 until a pass has found the archive current.
    passed: i64,
    bytes: u64,
    sha256: String,
}

impl Note {
    fn read(folder: &Path) -> Noted {
        match std::fs::read_to_string(folder.join(NOTE)) {
            Ok(text) => Note::parse(&text).map_or(Noted::Incomplete, Noted::Whole),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Noted::No,
            Err(_) => Noted::Incomplete,
        }
    }

    fn parse(text: &str) -> Option<Note> {
        let mut lines = text.lines();
        Some(Note {
            archive: lines.next()?.into(),
            fingerprint: lines.next()?.into(),
            passed: lines.next()?.parse().ok()?,
            bytes: lines.next()?.parse().ok()?,
            sha256: lines.next().filter(|sum| sum.len() == 64)?.into(),
        })
    }

    fn write(&self, folder: &Path) -> std::io::Result<()> {
        let coming = folder.join(format!("coming-{}.note", std::process::id()));
        let Note { archive, fingerprint, passed, bytes, sha256 } = self;
        std::fs::write(&coming, format!("{archive}\n{fingerprint}\n{passed}\n{bytes}\n{sha256}\n"))?;
        std::fs::rename(coming, folder.join(NOTE))
    }
}

/// `90s`, `30m`, `1h`, `2d`.
pub fn span(text: &str) -> Result<Duration, String> {
    let wrong = || format!("'{text}' is no time: a number with s, m, h or d");
    let at = text.len().checked_sub(1).filter(|at| text.is_char_boundary(*at)).ok_or_else(wrong)?;
    let (number, unit) = text.split_at(at);
    let unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => DAY as u64,
        _ => return Err(wrong()),
    };
    number.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)).map(Duration::from_secs).ok_or_else(wrong)
}

/// For whoever watches: an error if the newest archive is older than that and no pass has since found it current.
pub fn check(folder: &Path, max_age_hours: u32) -> Result<Kept, CliErr> {
    let kept = state(folder, false)?;
    if let Some(fault) = &kept.fault {
        return Err(CliErr::generic(format!("{fault}: {}", kept.text())));
    }
    if kept.age_secs < 0 || kept.confirmed_secs.is_some_and(|secs| secs < 0) {
        let what = if kept.age_secs < 0 { "the newest archive" } else { "the last call which found the newest archive current" };
        return Err(CliErr::generic(format!(
            "{what} is dated ahead of the clock of this machine, so how old it is cannot be told. Set the clock right; \
             if it is right now, it was ahead then: remove what is dated ahead: {}",
            kept.text()
        )));
    }
    let since = kept.confirmed_secs.map_or(kept.age_secs, |secs| secs.min(kept.age_secs));
    match since <= i64::from(max_age_hours) * 3600 {
        true => Ok(kept),
        false => Err(CliErr::generic(format!("older than {max_age_hours} h: {}", kept.text()))),
    }
}

fn state(folder: &Path, read_it: bool) -> Result<Kept, CliErr> {
    let failed = |e: std::io::Error| CliErr::generic(format!("{}: {e}", folder.display()));
    let all = moments(folder).map_err(failed)?;
    let newest = all.last().ok_or_else(|| CliErr::generic(format!("{} has no archive", folder.display())))?;
    let path = folder.join(name_of(*newest));
    let of_newest = match Note::read(folder) {
        Noted::Whole(note) if note.archive == name_of(*newest) && note.passed > 0 => Some(note),
        _ => None,
    };
    Ok(Kept {
        bytes: path.metadata().map_err(failed)?.len(),
        newest: path,
        age_secs: now() - newest,
        kept: all.len(),
        confirmed_secs: of_newest.map(|note| now() - note.passed),
        unchanged: None,
        fault: fault(folder, &name_of(*newest), read_it).map_err(failed)?.map(|fault| fault.why().to_string()),
    })
}

/// Kept are the newest `last`, and of each of the last `days` days the newest one.
fn too_many(mut all: Vec<i64>, last: usize, days: i64, now: i64) -> Vec<i64> {
    all.sort_unstable_by(|a, b| b.cmp(a));
    let mut seen = HashSet::new();
    let mut gone = Vec::new();
    for (n, moment) in all.into_iter().enumerate() {
        let day = moment.div_euclid(DAY);
        let of_its_day = seen.insert(day) && day > now.div_euclid(DAY) - days;
        // The newest is never one too many, whatever the numbers and the clock say.
        if n > 0 && n >= last && !of_its_day {
            gone.push(moment);
        }
    }
    gone
}

fn files(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    std::fs::read_dir(folder)?.map(|entry| Ok(entry?.path())).collect()
}

fn moments(folder: &Path) -> std::io::Result<Vec<i64>> {
    let mut all: Vec<i64> = files(folder)?.iter().filter_map(|file| moment_of(file.file_name()?.to_str()?)).collect();
    all.sort_unstable();
    Ok(all)
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

/// `servegit-20300131T180000Z.tar`. The days by the rule of the Gregorian calendar, years counted from March.
fn name_of(moment: i64) -> String {
    let (days, secs) = (moment.div_euclid(DAY) + 719_468, moment.rem_euclid(DAY));
    let (era, doe) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("servegit-{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z.tar", secs / 3600, secs / 60 % 60, secs % 60)
}

fn moment_of(name: &str) -> Option<i64> {
    let text = name.strip_prefix("servegit-")?.strip_suffix("Z.tar")?;
    let number = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(4, 6)?, number(6, 8)?);
    let (years, mp) = (year - i64::from(month <= 2), (month + 9) % 12);
    let (era, yoe) = (years.div_euclid(400), years.rem_euclid(400));
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * mp + 2) / 5 + day - 1 - 719_468;
    let moment = days * DAY + number(9, 11)? * 3600 + number(11, 13)? * 60 + number(13, 15)?;
    (name_of(moment) == name).then_some(moment) // and no other name that only looks like one
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_of_an_archive_is_its_moment_and_no_other_name_is_one() {
        for (moment, name) in [(0, "servegit-19700101T000000Z.tar"), (1_709_210_096, "servegit-20240229T123456Z.tar"), (1_798_790_399, "servegit-20270101T075959Z.tar")] {
            assert_eq!((name_of(moment).as_str(), moment_of(name)), (name, Some(moment)));
        }
        for wrong in ["servegit-20240230T123456Z.tar", "servegit-2024.tar", "servegit-20240229T123456Z.tar.part", "servegit-20240229T126056Z.tar", "notes.txt", "servegit-é0240229T12345Z.tar"] {
            assert_eq!(moment_of(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn of_old_archives_one_a_day_stays_and_the_newest_always() {
        let (now, hour) = (100 * DAY + 3600 * 12, 3600);
        let today: Vec<i64> = (0..6).map(|n| now - n * hour).collect();
        let before = [now - DAY, now - DAY - hour, now - 2 * DAY, now - 9 * DAY];
        let all = || [&before[..], &today[..]].concat();
        let gone = |last, days| too_many(all(), last, days, now);
        assert_eq!(gone(3, 3), [today[3], today[4], today[5], before[1], before[3]]);
        assert_eq!(gone(100, 0), [0; 0]);
        assert_eq!(gone(0, 0).len(), all().len() - 1);
        assert_eq!(too_many(vec![now - 50 * DAY], 1, 1, now), [0; 0]);
    }
}
