//! Transcript format versions: which parser reads which CLI version, and what
//! a transcript holds that its parser was not written for.
//!
//! Claude Code and Codex change their transcript formats from release to
//! release. grindstone reads an agent's transcripts with an [`Adapter`]: a
//! parser plus the [`FormatSpec`] it was written for. The spec names the CLI
//! versions the parser was verified on with real transcripts
//! (`verified_min..=verified_max`) and the shapes it knows: entry types it
//! reads or deliberately skips, the fields of the objects it reads, the tag
//! values it dispatches on, the fields it adds up as counts.
//!
//! An agent's adapters form a registry ordered by version
//! ([`crate::adapters`]). [`select`] picks the adapter for the CLI version a
//! transcript declares. While the parser reads, a [`FormatCheck`] compares
//! what it meets with the spec, and every difference becomes a diagnostic
//! (see [`crate::diagnostics`]):
//!
//! - the CLI version against the verified range: `version_older` (warning),
//!   `version_newer` (info), `version_missing`, `version_unparsable`;
//! - schema drift: `unknown_type`, `unknown_field`, `unknown_variant`;
//! - broken assumptions: `missing_field`, `unexpected_value`,
//!   `usage_not_recorded`.
//!
//! A newer CLI whose transcripts raise nothing but `version_newer` matches
//! the spec as far as the checks see; one that also raises drift changed its
//! format. Either way the rows are derived: checks never stop a parse.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diagnostics::{self as diag, Diagnostics, Severity};
use crate::session::{Provenance, SessionOutput};

// ---------------------------------------------------------------------------
// CLI versions
// ---------------------------------------------------------------------------

/// A CLI version, `MAJOR.MINOR.PATCH[-PRE][+BUILD]`, ordered as semver orders
/// it: `0.166.0-alpha.6 < 0.166.0`. Missing minor or patch parts count as 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<Ident>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ident {
    Num(u64),
    Alpha(String),
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Ident::Num(a), Ident::Num(b)) => a.cmp(b),
            (Ident::Num(_), Ident::Alpha(_)) => Ordering::Less,
            (Ident::Alpha(_), Ident::Num(_)) => Ordering::Greater,
            (Ident::Alpha(a), Ident::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.split_once('+').map_or(s, |(v, _)| v);
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let mut parts = [0u64; 3];
        for (n, part) in core.split('.').enumerate() {
            if n == 3 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            parts[n] = part.parse().ok()?;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(p) => p
                .split('.')
                .map(|id| match id.parse::<u64>() {
                    _ if id.is_empty() => None,
                    Ok(v) if id.bytes().all(|b| b.is_ascii_digit()) => Some(Ident::Num(v)),
                    _ => Some(Ident::Alpha(id.to_string())),
                })
                .collect::<Option<Vec<_>>>()?,
        };
        Some(Version { core: parts, pre })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater, // a release follows its pre-releases
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// How a CLI version relates to the versions an adapter was verified on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    /// Inside the verified range.
    Verified,
    /// Newer than the newest verified version: read as if unchanged.
    Newer,
    /// No version, or one that does not parse.
    Unknown,
    /// Older than the oldest verified version: the format may differ.
    Older,
}

impl Fit {
    pub fn as_str(self) -> &'static str {
        match self {
            Fit::Verified => "verified",
            Fit::Newer => "newer",
            Fit::Unknown => "unknown",
            Fit::Older => "older",
        }
    }
}

// ---------------------------------------------------------------------------
// Format specs and adapters
// ---------------------------------------------------------------------------

/// What one adapter knows about the format it reads. Every list is sorted
/// and free of duplicates (a test checks), so lookups are binary searches.
#[derive(Debug)]
pub struct FormatSpec {
    /// `<agent>/<version line>`, for example `claude-code/2.1`: the CLI line
    /// whose format this adapter reads. Recorded with every session.
    pub id: &'static str,
    /// `claude-code` | `codex`
    pub agent: &'static str,
    /// Oldest and newest CLI version the parser was checked against on real
    /// transcripts. Versions between them read as verified.
    pub verified_min: &'static str,
    pub verified_max: &'static str,
    /// Entry types the parser turns into rows.
    pub modeled: &'static [&'static str],
    /// Entry types seen in the verified range and deliberately skipped.
    pub known: &'static [&'static str],
    /// Objects the parser reads, by path, with the fields seen in the
    /// verified range.
    pub objects: &'static [ObjectShape],
    /// Tags the parser dispatches on, by path, with the values seen.
    pub variants: &'static [Variants],
}

/// The fields of one object the parser reads.
#[derive(Debug)]
pub struct ObjectShape {
    /// `<entry type>[.<field>...]`, for example `assistant.message.usage`.
    pub path: &'static str,
    /// Every field seen at this path in the verified range.
    pub known: &'static [&'static str],
    /// Fields the parser relies on: `missing_field` when absent.
    pub required: &'static [&'static str],
    /// Fields the parser adds up: `unexpected_value` unless an integer or null.
    pub counts: &'static [&'static str],
    /// Severity of a field not in `known`.
    pub unknown: Severity,
}

/// The values of one discriminating tag (a block's or item's `type`).
#[derive(Debug)]
pub struct Variants {
    pub path: &'static str,
    pub known: &'static [&'static str],
    /// Severity of a value not in `known`.
    pub unknown: Severity,
}

/// Whether the parser reads an entry type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryClass {
    Modeled,
    /// Known and deliberately skipped.
    Known,
    /// Never seen: reported as `unknown_type` and skipped.
    Unknown,
}

impl FormatSpec {
    pub fn fit(&self, version: &str) -> Fit {
        let (Some(v), Some(min), Some(max)) = (
            Version::parse(version),
            Version::parse(self.verified_min),
            Version::parse(self.verified_max),
        ) else {
            return Fit::Unknown;
        };
        if v < min {
            Fit::Older
        } else if v > max {
            Fit::Newer
        } else {
            Fit::Verified
        }
    }

    pub fn entry_class(&self, kind: &str) -> EntryClass {
        if contains(self.modeled, kind) {
            EntryClass::Modeled
        } else if contains(self.known, kind) {
            EntryClass::Known
        } else {
            EntryClass::Unknown
        }
    }

    fn object(&self, path: &str) -> Option<&ObjectShape> {
        self.objects.iter().find(|o| o.path == path)
    }

    fn variants(&self, path: &str) -> Option<&Variants> {
        self.variants.iter().find(|v| v.path == path)
    }

    /// Every list that must be sorted and duplicate-free, named for errors.
    pub fn lists(&self) -> Vec<(String, &'static [&'static str])> {
        let mut out = vec![
            (format!("{}.modeled", self.id), self.modeled),
            (format!("{}.known", self.id), self.known),
        ];
        for o in self.objects {
            out.push((format!("{} {}.known", self.id, o.path), o.known));
            out.push((format!("{} {}.required", self.id, o.path), o.required));
            out.push((format!("{} {}.counts", self.id, o.path), o.counts));
        }
        for v in self.variants {
            out.push((format!("{} {}.known", self.id, v.path), v.known));
        }
        out
    }
}

fn contains(sorted: &[&str], s: &str) -> bool {
    sorted.binary_search(&s).is_ok()
}

/// One version of an agent's transcript format and the parser that reads
/// it: the strategy [`select`] picks per transcript.
pub struct Adapter<D> {
    pub spec: &'static FormatSpec,
    pub derive: D,
}

/// The adapter for `version` from `adapters`, which are ordered by version
/// (oldest first, non-empty): the one whose verified range holds it, else
/// the newest one verified below it (formats change forward), else the
/// oldest. Without a usable version, the newest.
pub fn select<'r, D>(adapters: &'r [Adapter<D>], version: Option<&str>) -> &'r Adapter<D> {
    let newest = adapters.last().expect("an agent has at least one adapter");
    let Some(v) = version.and_then(Version::parse) else {
        return newest;
    };
    let min = |a: &Adapter<D>| Version::parse(a.spec.verified_min);
    adapters
        .iter()
        .rev()
        .find(|a| min(a).is_some_and(|m| m <= v))
        .unwrap_or(&adapters[0])
}

// ---------------------------------------------------------------------------
// The check that runs along a parse
// ---------------------------------------------------------------------------

/// Which adapter read a session and how its CLI versions fit it.
#[derive(Clone, Debug, Default, Serialize)]
pub struct FormatSummary {
    /// [`FormatSpec::id`] of the adapter that read the session.
    pub adapter: &'static str,
    /// The worst [`Fit`] over the session's CLI versions: `older` before
    /// `unknown` before `newer` before `verified`.
    pub fit: &'static str,
    /// Every CLI version the session's entries name, in first-seen order.
    pub cli_versions: Vec<String>,
}

/// Compares what a parser meets with its adapter's [`FormatSpec`] and
/// collects the session's diagnostics.
pub struct FormatCheck {
    spec: &'static FormatSpec,
    /// The main transcript as a whole, for findings about the whole file.
    origin: Provenance,
    pub(crate) diags: Diagnostics,
    versions: Vec<(String, Provenance)>,
    unknown_types: BTreeMap<String, u64>,
}

impl FormatCheck {
    pub fn new(spec: &'static FormatSpec, origin: Provenance) -> FormatCheck {
        FormatCheck {
            spec,
            origin,
            diags: Diagnostics::default(),
            versions: Vec::new(),
            unknown_types: BTreeMap::new(),
        }
    }

    pub fn spec(&self) -> &'static FormatSpec {
        self.spec
    }

    /// CLI versions seen so far, in first-seen order.
    pub fn versions(&self) -> impl Iterator<Item = &str> {
        self.versions.iter().map(|(v, _)| v.as_str())
    }

    pub(crate) fn note(&mut self, kind: &'static str, detail: &str, at: &Provenance) {
        self.diags.note(kind, detail, at);
    }

    pub(crate) fn note_as(
        &mut self,
        kind: &'static str,
        detail: &str,
        severity: Severity,
        at: &Provenance,
    ) {
        self.diags.note_as(kind, detail, severity, at);
    }

    /// Classify an entry type; an unknown one is reported and tallied.
    pub(crate) fn entry_type(&mut self, kind: &str, at: &Provenance) -> EntryClass {
        let class = self.spec.entry_class(kind);
        if class == EntryClass::Unknown {
            *self.unknown_types.entry(kind.to_string()).or_default() += 1;
            self.diags.note(diag::UNKNOWN_TYPE, kind, at);
        }
        class
    }

    /// The CLI version an entry names.
    pub(crate) fn version(&mut self, version: &str, at: &Provenance) {
        if !self.versions.iter().any(|(v, _)| v == version) {
            self.versions.push((version.to_string(), at.clone()));
        }
    }

    /// The field names of the object at `path`, checked against its shape.
    pub(crate) fn keys<'k>(
        &mut self,
        path: &str,
        keys: impl IntoIterator<Item = &'k str>,
        at: &Provenance,
    ) {
        let Some(shape) = self.spec.object(path) else {
            return;
        };
        let mut present = [false; 8];
        assert!(
            shape.required.len() <= present.len(),
            "{path}: too many required fields"
        );
        for k in keys {
            if let Ok(i) = shape.required.binary_search(&k) {
                present[i] = true;
            }
            if !contains(shape.known, k) {
                let detail = format!("{path}.{k}");
                self.diags
                    .note_as(diag::UNKNOWN_FIELD, &detail, shape.unknown, at);
            }
        }
        for (i, &k) in shape.required.iter().enumerate() {
            if !present[i] {
                self.diags
                    .note(diag::MISSING_FIELD, &format!("{path}.{k}"), at);
            }
        }
    }

    /// An object the parser reads: its fields, required fields and counts.
    pub(crate) fn object(&mut self, path: &str, value: &Value, at: &Provenance) {
        let Some(shape) = self.spec.object(path) else {
            return;
        };
        let Some(map) = value.as_object() else {
            self.diags.note(diag::UNEXPECTED_VALUE, path, at);
            return;
        };
        for k in map.keys() {
            if !contains(shape.known, k) {
                let detail = format!("{path}.{k}");
                self.diags
                    .note_as(diag::UNKNOWN_FIELD, &detail, shape.unknown, at);
            }
        }
        for &k in shape.required {
            if !map.contains_key(k) {
                self.diags
                    .note(diag::MISSING_FIELD, &format!("{path}.{k}"), at);
            }
        }
        self.counts(path, |k| map.get(k), at);
    }

    /// The count fields of the object at `path`, as `get` finds them: each
    /// must be an integer or null.
    pub(crate) fn counts<'v>(
        &mut self,
        path: &str,
        get: impl Fn(&str) -> Option<&'v Value>,
        at: &Provenance,
    ) {
        let Some(shape) = self.spec.object(path) else {
            return;
        };
        for &k in shape.counts {
            match get(k) {
                None | Some(Value::Null) => {}
                Some(v) if v.is_i64() || v.is_u64() => {}
                Some(_) => self
                    .diags
                    .note(diag::UNEXPECTED_VALUE, &format!("{path}.{k}"), at),
            }
        }
    }

    /// A tag value the parser dispatches on.
    pub(crate) fn variant(&mut self, path: &str, tag: Option<&str>, at: &Provenance) {
        let Some(vs) = self.spec.variants(path) else {
            return;
        };
        let tag = tag.unwrap_or("<none>");
        if !contains(vs.known, tag) {
            self.diags.note_as(
                diag::UNKNOWN_VARIANT,
                &format!("{path}={tag}"),
                vs.unknown,
                at,
            );
        }
    }

    /// A field the parser relies on in this case (`field`: `<path>.<name>`).
    pub(crate) fn require(&mut self, present: bool, field: &str, at: &Provenance) {
        if !present {
            self.diags.note(diag::MISSING_FIELD, field, at);
        }
    }

    /// Versions read with an adapter other than this one's (`adapter_of`
    /// maps a version to the adapter the registry would pick for it).
    pub fn mixed_adapters(&mut self, adapter_of: impl Fn(&str) -> &'static str) {
        let own = self.spec.id;
        let other: Vec<(String, Provenance)> = self
            .versions
            .iter()
            .filter(|(v, _)| adapter_of(v) != own)
            .cloned()
            .collect();
        for (v, at) in other {
            let detail = format!("{v} -> {}", adapter_of(&v));
            self.diags.note(diag::ADAPTER_MISMATCH, &detail, &at);
        }
    }

    /// Version findings, then everything into `out`: diagnostics (named for
    /// `out.session_id`), unknown types and the format summary.
    pub fn finish(mut self, out: &mut SessionOutput) {
        let mut fit = if self.versions.is_empty() {
            self.diags
                .note(diag::VERSION_MISSING, "", &self.origin.clone());
            Fit::Unknown
        } else {
            Fit::Verified
        };
        for (v, at) in &self.versions {
            let f = self.spec.fit(v);
            match f {
                Fit::Verified => {}
                Fit::Older => self.diags.note(diag::VERSION_OLDER, v, at),
                Fit::Newer => self.diags.note(diag::VERSION_NEWER, v, at),
                Fit::Unknown => self.diags.note(diag::VERSION_UNPARSABLE, v, at),
            }
            fit = fit.max(f);
        }
        out.diagnostics = self.diags.into_rows(&out.session_id);
        out.unknown_types = self.unknown_types;
        out.format = FormatSummary {
            adapter: self.spec.id,
            fit: fit.as_str(),
            cli_versions: self.versions.into_iter().map(|(v, _)| v).collect(),
        };
        if let Some(s) = &mut out.session {
            s.format_adapter = out.format.adapter;
            s.format_fit = out.format.fit;
        }
    }
}

// ---------------------------------------------------------------------------
// Field names of a raw JSON line
// ---------------------------------------------------------------------------

/// The field names of the JSON object in `bytes`, values skipped; `None`
/// if it is not an object. Names without escapes borrow from `bytes`.
pub(crate) fn object_keys(bytes: &[u8]) -> Option<Vec<Cow<'_, str>>> {
    serde_json::from_slice::<Keys>(bytes).ok().map(|k| k.0)
}

struct Keys<'a>(Vec<Cow<'a, str>>);

struct Key<'a>(Cow<'a, str>);

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Key<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a field name")
            }
            fn visit_borrowed_str<E: de::Error>(self, s: &'de str) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Borrowed(s)))
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Owned(s.to_string())))
            }
        }
        d.deserialize_str(V)
    }
}

impl<'de> Deserialize<'de> for Keys<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Keys<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Keys<'de>, A::Error> {
                let mut keys = Vec::new();
                while let Some(Key(k)) = map.next_key()? {
                    map.next_value::<IgnoredAny>()?;
                    keys.push(k);
                }
                Ok(Keys(keys))
            }
        }
        d.deserialize_map(V)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap_or_else(|| panic!("{s} parses"))
    }

    #[test]
    fn versions_order_as_semver() {
        let ordered = [
            "0.158.0-alpha.2",
            "0.163.0-alpha.10.2",
            "0.166.0-alpha.5.1",
            "0.166.0-alpha.6",
            "0.166.0-beta",
            "0.166.0",
            "0.166.1",
            "2.1",
            "2.1.245",
            "2.1.322",
            "2.10.0",
        ];
        for w in ordered.windows(2) {
            assert!(v(w[0]) < v(w[1]), "{} < {}", w[0], w[1]);
        }
        assert_eq!(v("2.1"), v("2.1.0"));
        assert_eq!(v("1.2.3+build.7"), v("1.2.3"));
        for bad in ["", "x", "2.1.x", "1.2.3.4", "1..2", "1.2.3-", "1.2.3-a..b"] {
            assert!(Version::parse(bad).is_none(), "{bad:?} must not parse");
        }
    }

    static OLD: FormatSpec = FormatSpec {
        id: "test/1",
        agent: "test",
        verified_min: "1.0.0",
        verified_max: "1.4.0",
        modeled: &[],
        known: &[],
        objects: &[],
        variants: &[],
    };
    static NEW: FormatSpec = FormatSpec {
        id: "test/2",
        agent: "test",
        verified_min: "2.0.0",
        verified_max: "2.3.0",
        modeled: &[],
        known: &[],
        objects: &[],
        variants: &[],
    };
    static REGISTRY: &[Adapter<()>] = &[
        Adapter {
            spec: &OLD,
            derive: (),
        },
        Adapter {
            spec: &NEW,
            derive: (),
        },
    ];

    #[test]
    fn select_picks_the_adapter_verified_for_a_version() {
        let pick = |ver: Option<&str>| select(REGISTRY, ver).spec.id;
        assert_eq!(pick(Some("1.2.0")), "test/1");
        assert_eq!(pick(Some("2.1.0")), "test/2");
        // between ranges: the newest adapter verified below the version
        assert_eq!(pick(Some("1.9.0")), "test/1");
        // outside every range
        assert_eq!(pick(Some("0.9.0")), "test/1");
        assert_eq!(pick(Some("3.0.0")), "test/2");
        // no usable version: the newest
        assert_eq!(pick(None), "test/2");
        assert_eq!(pick(Some("garbage")), "test/2");
    }

    #[test]
    fn fit_compares_with_the_verified_range() {
        assert_eq!(OLD.fit("1.0.0"), Fit::Verified);
        assert_eq!(OLD.fit("1.4.0"), Fit::Verified);
        assert_eq!(OLD.fit("1.4.0-rc.1"), Fit::Verified);
        assert_eq!(OLD.fit("1.0.0-rc.1"), Fit::Older);
        assert_eq!(OLD.fit("1.4.1"), Fit::Newer);
        assert_eq!(OLD.fit("one"), Fit::Unknown);
    }

    #[test]
    fn a_version_another_adapter_reads_is_reported() {
        let at = Provenance::default();
        let mut check = FormatCheck::new(&OLD, at.clone());
        check.version("1.2.0", &at);
        check.version("2.1.0", &at);
        check.mixed_adapters(|v| select(REGISTRY, Some(v)).spec.id);
        let mut out = SessionOutput::default();
        check.finish(&mut out);
        let got: Vec<_> = out
            .diagnostics
            .iter()
            .map(|d| (d.kind, d.detail.as_str(), d.severity))
            .collect();
        assert_eq!(
            got,
            [
                ("adapter_mismatch", "2.1.0 -> test/2", "warning"),
                ("version_newer", "2.1.0", "info"),
            ]
        );
        assert_eq!((out.format.adapter, out.format.fit), ("test/1", "newer"));
    }

    #[test]
    fn object_keys_reads_names_only() {
        let keys = object_keys(br#"{"a":1,"bA":{"x":[1,2]},"c":"s"}"#).unwrap();
        assert_eq!(keys, ["a", "bA", "c"]);
        assert!(matches!(keys[0], Cow::Borrowed(_)));
        assert!(object_keys(b"[1,2]").is_none());
    }
}
