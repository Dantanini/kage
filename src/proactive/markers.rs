use super::Kind;

const OPEN: &str = "[KAGE_LOOP:";
const CLOSE: &str = "[KAGE_LOOP_CLOSE:";
const MAX_MARKERS: usize = 3;

#[derive(Debug, Clone)]
pub(super) struct Registration {
    pub(super) kind: Kind,
    pub(super) about: String,
    pub(super) expires: Option<u16>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Markers {
    pub(super) open: Vec<Registration>,
    pub(super) close: Vec<String>,
}

impl Markers {
    pub(crate) fn extend(&mut self, other: Self) {
        self.open.extend(
            other
                .open
                .into_iter()
                .take(MAX_MARKERS.saturating_sub(self.open.len())),
        );
        self.close.extend(
            other
                .close
                .into_iter()
                .take(MAX_MARKERS.saturating_sub(self.close.len())),
        );
    }

    pub(super) fn is_empty(&self) -> bool {
        self.open.is_empty() && self.close.is_empty()
    }
}

fn parse_open(body: &str) -> Option<Registration> {
    let (kind, fields) = body.trim().strip_prefix("kind=")?.split_once(',')?;
    let kind = match kind.trim() {
        "question" => Kind::Question,
        "claim" => Kind::Claim,
        "decision" => Kind::Decision,
        _ => return None,
    };
    let mut about = fields.trim().strip_prefix("about=")?;
    let mut expires = None;
    if let Some((summary, tail)) = about.rsplit_once(',') {
        if let Some(days) = tail.trim().strip_prefix("expires=") {
            let days = days.trim().strip_suffix('d')?.parse::<u16>().ok()?;
            if days == 0 {
                return None;
            }
            about = summary;
            expires = Some(days);
        }
    }
    let about = about.trim();
    if about.is_empty() || about.chars().count() > 500 {
        return None;
    }
    Some(Registration {
        kind,
        about: about.to_string(),
        expires,
    })
}

fn parse_close(body: &str) -> Option<String> {
    let id = body.trim().strip_prefix("id=")?.trim();
    id.strip_prefix('L')?.parse::<u64>().ok()?;
    Some(id.into())
}

pub(crate) fn hides_marker_line(line: &str) -> bool {
    let line = line.trim();
    [OPEN, CLOSE].into_iter().any(|prefix| {
        line.starts_with(prefix) || (line.starts_with("[KAGE_L") && prefix.starts_with(line))
    })
}

pub(crate) fn extract_markers(text: &str) -> (String, Markers) {
    let mut markers = Markers::default();
    let mut clean = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if !hides_marker_line(line) {
            clean.push_str(line);
            continue;
        }
        let Some(body) = trimmed.strip_suffix(']') else {
            continue;
        };
        if let Some(body) = body
            .strip_prefix(OPEN)
            .filter(|_| markers.open.len() < MAX_MARKERS)
        {
            markers.open.extend(parse_open(body));
        } else if let Some(body) = body
            .strip_prefix(CLOSE)
            .filter(|_| markers.close.len() < MAX_MARKERS)
        {
            markers.close.extend(parse_close(body));
        }
    }
    (clean, markers)
}
