//! Pre-passes: non-ReproIn hierarchy collapse, Unknown/ rescue, physio
//! stranded in Unknown/, all-discard purge.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

use super::*;
use crate::tables::{PROVENANCE_TSV, is_datatype};

re!(BIDS_ENTITY_SUFFIX_RE, r"\A[A-Za-z0-9_-]+\z");
re!(
    PHYSIO_STEM_RE,
    r"^[0-9]+_(?P<proto>.+)_recording-(?P<label>[A-Za-z0-9]+)_physio$"
);
re!(LEADING_SN_RE, r"^[0-9]+_(.+)$");
re!(SES_DIR_RE, r"[/\\]ses-([A-Za-z0-9]+)[/\\]");

/// `int(digits):02d` without overflow.
fn pad2(digits: &str) -> String {
    let d = digits.trim_start_matches('0');
    format!("{:0>2}", if d.is_empty() { "0" } else { d })
}

/// Match dcm2niix `-bi` / `-bv` under `-f %H`: keep ASCII alphanumerics
/// (case preserved, `sub-`/`ses-` not stripped), capped at 123 chars (`kReproinStr - 5`).
pub(super) fn sanitize_explicit_label(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(123)
        .collect()
}

/// Given labels belong to the series this conversion wrote: not to stems that
/// had any file in `Unknown/` before (adjusted if root collapse shortened the
/// path) and, if the host does not know these, not to a tree with more than
/// one PatientID across its provenance tables.
fn labels_not_for(cx: &Cx, stem: &str) -> bool {
    let given = |o: &Option<String>| o.as_deref().is_some_and(|s| !s.is_empty());
    if !given(&cx.opts.subject) && !given(&cx.opts.session) {
        return false;
    }
    if let Some(earlier) = &cx.opts.earlier_unknown {
        let before = format!("{}{stem}", cx.collapsed_from);
        return earlier
            .iter()
            .any(|p| p.strip_prefix(&before).is_some_and(|r| r.starts_with('.')));
    }
    let ids: BTreeSet<String> = cx
        .fs
        .rglob("", PROVENANCE_TSV)
        .into_iter()
        .flat_map(|p| load_provenance(cx.fs, parent(&p)))
        .filter(|r| r.get("StudyInstanceUID") != "StudyInstanceUID")
        .map(|r| r.get("PatientID").trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    ids.len() > 1
}

fn explicit_subject(cx: &Cx) -> Option<String> {
    cx.opts
        .subject
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(sanitize_explicit_label)
}

/// Session for a rescued series when one was given: the one dcm2niix used for
/// the named series of this study if it is unique, else the given label (may be empty).
fn explicit_session(cx: &Cx, rows: &[Row], row: &Row) -> Option<String> {
    let raw = cx.opts.session.as_deref().filter(|s| !s.is_empty())?;
    let suid = row.get("StudyInstanceUID");
    if !suid.is_empty() {
        let mut seen = BTreeSet::new();
        for r in rows {
            if r.get("StudyInstanceUID") == suid
                && let Some(m) = SES_DIR_RE.captures(r.get("OutputStem"))
            {
                seen.insert(m.get(1).unwrap().as_str());
            }
        }
        if seen.len() == 1 {
            return Some(seen.into_iter().next().unwrap().to_string());
        }
    }
    Some(match raw {
        "{date}" | "DATE" => sanitize_explicit_label(row.get("StudyDate")),
        s => sanitize_explicit_label(s),
    })
}

/// `_maybe_collapse_nonreproin_root`.
pub fn maybe_collapse_nonreproin_root(cx: &mut Cx, out_root: &str) -> Res<bool> {
    let fs = &mut *cx.fs;
    let tsvs = fs.rglob(out_root, PROVENANCE_TSV);
    if tsvs.len() != 1 {
        return Ok(false);
    }
    let study_root = parent(&tsvs[0]).to_string();
    if study_root == out_root {
        return Ok(false);
    }
    let mut chain = Vec::new();
    let mut cursor = study_root.clone();
    while cursor != out_root {
        chain.push(cursor.clone());
        let p = parent(&cursor).to_string();
        let sib = fs.iterdir(&p);
        if sib.len() != 1 || sib[0] != cursor {
            return Ok(false);
        }
        cursor = p;
    }
    let rows = load_provenance(fs, &study_root);
    if rows.is_empty() || rows.iter().any(|r| r.get("OutputStem").starts_with("sub-")) {
        return Ok(false);
    }
    let children = fs.iterdir(&study_root);
    if children.iter().any(|c| fs.exists(&join(out_root, name(c)))) {
        return Ok(false);
    }
    for c in &children {
        fs.replace(c, &join(out_root, name(c)))?;
    }
    for d in &chain {
        let _ = fs.rmdir(d);
    }
    cx.collapsed_from = format!("{study_root}/");
    Ok(true)
}

/// `_purge_all_discard_unknown`.
pub fn purge_all_discard_unknown(cx: &mut Cx, root: &str) -> Res<bool> {
    let fs = &mut *cx.fs;
    let unknown = join(root, "Unknown");
    if !fs.is_dir(&unknown) {
        return Ok(false);
    }
    let jsons = fs.glob(&unknown, "*.json");
    if jsons.is_empty() {
        return Ok(false);
    }
    let mut discard = BTreeSet::new();
    for jp in &jsons {
        let Some(d) = fs.try_obj(jp)? else {
            return Ok(false);
        };
        let ok = match d.get("BidsGuess") {
            Some(Value::Array(g)) if !g.is_empty() => {
                py_str(g.first()).trim().to_lowercase() == "discard"
            }
            _ => false,
        };
        if !ok {
            return Ok(false);
        }
        discard.insert(name(jp).strip_suffix(".json").unwrap().to_string());
    }
    for p in fs.iterdir(&unknown) {
        if fs.is_dir(&p) {
            return Ok(false);
        }
        let sfx = vfs::suffix(&p);
        if !fs.is_file(&p) || sfx.to_lowercase() == ".json" {
            continue;
        }
        let n = name(&p);
        let stem = n
            .strip_suffix(".nii.gz")
            .unwrap_or(&n[..n.len() - sfx.len()]);
        if !discard.contains(stem) {
            return Ok(false);
        }
    }
    fs.rmtree(&unknown)?;
    Ok(true)
}

struct Candidate {
    target_dir: String,
    base_stem: String,
    run_template: String,
    src_stem: String,
    sn: i64,
    json_name: String,
    chosen: Option<String>,
}

/// `_rescue_unknown_dir`.
pub fn rescue_unknown_dir(cx: &mut Cx, root: &str) -> Res<usize> {
    let unknown = join(root, "Unknown");
    if !cx.fs.is_dir(&unknown) {
        return Ok(0);
    }
    let rows = load_provenance(cx.fs, root);
    if rows.is_empty() {
        return Ok(0);
    }
    let mut prov: HashMap<(String, i64), usize> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        prov.insert((r.get("StudyInstanceUID").to_string(), r.sn), i);
    }
    // Study-scoped `ses-<X>` recovery for session-first protocols.
    let mut study_session: HashMap<String, String> = HashMap::new();
    let mut blocked: BTreeSet<String> = BTreeSet::new();
    for r in &rows {
        let suid = r.get("StudyInstanceUID");
        if suid.is_empty() || blocked.contains(suid) {
            continue;
        }
        let label = ["ProtocolName", "SeriesDescription"]
            .iter()
            .find_map(|f| SES_PROTOCOL_RE.captures(r.get(f)))
            .map(|m| {
                m[1].chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .collect::<String>()
            })
            .unwrap_or_default();
        if label.is_empty() {
            continue;
        }
        match study_session.get(suid) {
            None => {
                study_session.insert(suid.to_string(), label);
            }
            Some(prev) if *prev != label => {
                study_session.remove(suid);
                blocked.insert(suid.to_string());
            }
            _ => {}
        }
    }
    let explicit_subj = explicit_subject(cx);
    let mut derived_moved = 0;
    let mut cands: Vec<Candidate> = Vec::new();
    for jp in cx.fs.glob(&unknown, "*.json") {
        let Some(data) = cx.fs.try_obj(&jp)? else {
            continue;
        };
        let Some(Value::Array(guess)) = data.get("BidsGuess") else {
            continue;
        };
        if guess.len() < 2 {
            continue;
        }
        let datatype = py_str(guess.first()).trim().to_string();
        let mut es = py_str(guess.get(1));
        let src_stem = name(&jp).strip_suffix(".json").unwrap().to_string();
        let dl = datatype.to_lowercase();
        if dl == "discard" || dl == "derived" {
            let dest = join(root, "derivatives/scanner/Unknown");
            let r = cx.fs.mkdirs(&dest).and_then(|_| {
                move_stem_files(cx.fs, &join(&unknown, &src_stem), &join(&dest, &src_stem))
            });
            match r {
                Ok(_) => derived_moved += 1,
                Err(Error::Exists(_)) => {}
                Err(e) if cx.opts.strict => return Err(e),
                Err(_) => {}
            }
            continue;
        }
        if dl.is_empty() || !is_datatype(&dl) || !BIDS_ENTITY_SUFFIX_RE.is_match(&es) {
            continue;
        }
        if labels_not_for(cx, &join(&unknown, &src_stem)) {
            continue;
        }
        let fields = [
            py_str(data.get("ProtocolName")),
            py_str(data.get("SeriesDescription")),
        ];
        if dl == "func" && !es.contains("_task-") {
            let task = fields
                .iter()
                .find_map(|s| TASK_RE.captures(s))
                .map_or("rest".into(), |m| m[1].to_string());
            es = format!("_task-{task}{es}");
        }
        es = RUN_ENTITY_RE.replace_all(&es, "").into_owned();
        if let Some(run) = fields.iter().find_map(|s| RUN_PROTOCOL_RE.captures(s)) {
            es = insert_run_entity(&es, &format!("run-{}", pad2(&run[1])));
        }
        let suid = py_str(data.get("StudyInstanceUID"));
        let sn = py_int_value(data.get("SeriesNumber")).unwrap_or(0);
        let Some(&ri) = prov.get(&(suid.clone(), sn)) else {
            continue;
        };
        let row = &rows[ri];
        let subj = explicit_subj
            .clone()
            .unwrap_or_else(|| heudiconv_subject_token(row.get("PatientID")));
        let sess = explicit_session(cx, &rows, row)
            .or_else(|| study_session.get(&suid).cloned())
            .unwrap_or_else(|| {
                session_token_from_studydatetime(row.get("StudyDate"), row.get("StudyTime"))
            });
        if subj.is_empty() || sess.is_empty() {
            continue;
        }
        let (sub, ses) = (format!("sub-{subj}"), format!("ses-{sess}"));
        cands.push(Candidate {
            target_dir: join(root, &format!("{sub}/{ses}/{datatype}")),
            base_stem: format!("{sub}_{ses}{es}"),
            run_template: format!("{sub}_{ses}{}", insert_run_entity(&es, "run-{idx}")),
            src_stem,
            sn,
            json_name: name(&jp).to_string(),
            chosen: None,
        });
    }
    let family_exists = |fs: &Vfs, dir: &str, stem: &str| {
        [".nii.gz", ".nii", ".json", ".bvec", ".bval"]
            .iter()
            .any(|e| fs.exists(&join(dir, &format!("{stem}{e}"))))
    };
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new(); // first index -> members
    let mut key_first: HashMap<(String, String), usize> = HashMap::new();
    for (i, c) in cands.iter().enumerate() {
        let first = *key_first
            .entry((c.target_dir.clone(), c.base_stem.clone()))
            .or_insert(i);
        groups.entry(first).or_default().push(i);
    }
    for (_, mut members) in groups {
        let (dir, base) = (
            cands[members[0]].target_dir.clone(),
            cands[members[0]].base_stem.clone(),
        );
        if members.len() == 1 && !family_exists(cx.fs, &dir, &base) {
            cands[members[0]].chosen = Some(base);
            continue;
        }
        members.sort_by_key(|&i| cands[i].sn);
        let tmpl = cands[members[0]].run_template.clone();
        let fill = |idx: usize| tmpl.replace("{idx}", &format!("{idx:02}"));
        let mut free = (1..100).filter(|&i| !family_exists(cx.fs, &dir, &fill(i)));
        let picks: Vec<Option<usize>> = members.iter().map(|_| free.next()).collect();
        if picks.iter().all(Option::is_some) {
            for (&m, p) in members.iter().zip(picks) {
                cands[m].chosen = Some(
                    cands[m]
                        .run_template
                        .replace("{idx}", &format!("{:02}", p.unwrap())),
                );
            }
        }
    }
    let mut rescued = 0;
    for c in &cands {
        let Some(chosen) = &c.chosen else { continue };
        match move_stem_files(
            cx.fs,
            &join(&unknown, &c.src_stem),
            &join(&c.target_dir, chosen),
        ) {
            Ok(n) if n > 0 => rescued += 1,
            Ok(_) => {}
            Err(Error::Exists(_)) => {
                cx.log(format!(
                    "reproinx: Unknown/-rescue collision — kept {} (target {chosen} already present)",
                    c.json_name
                ));
                if cx.opts.strict {
                    return err(format!("{chosen} already exists"));
                }
            }
            Err(e) => {
                cx.log(format!(
                    "reproinx: Unknown/-rescue failed for {}: {e}",
                    c.json_name
                ));
                if cx.opts.strict {
                    return Err(e);
                }
            }
        }
    }
    rescued += rescue_unknown_physio(cx, &unknown, root, &rows)?;
    if derived_moved > 0 {
        cx.log(format!("  {root}: moved {derived_moved} derived/discard stem(s) from Unknown/ to derivatives/scanner/"));
    }
    if cx.fs.is_dir(&unknown) && cx.fs.iterdir(&unknown).is_empty() {
        let _ = cx.fs.rmdir(&unknown);
    }
    Ok(rescued)
}

/// `_session_token_from_studydatetime`.
fn session_token_from_studydatetime(sd: &str, st: &str) -> String {
    let (sd, st) = (sd.trim(), st.trim());
    let digits =
        |s: &str, n: usize| s.len() >= n && s.as_bytes()[..n].iter().all(u8::is_ascii_digit);
    if !digits(sd, 8) || !digits(st, 6) {
        return String::new();
    }
    format!("{}T{}", &sd[..8], &st[..6])
}

/// `_physio_match_key`.
fn physio_match_key(stem: &str) -> (Option<String>, Option<String>) {
    (
        TASK_TOKEN_RE.captures(stem).map(|m| m[1].to_string()),
        RUN_PROTOCOL_RE.captures(stem).map(|m| pad2(&m[1])),
    )
}

/// `_rescue_unknown_physio`.
fn rescue_unknown_physio(cx: &mut Cx, unknown: &str, root: &str, rows: &[Row]) -> Res<usize> {
    let mut stems = BTreeSet::new();
    for p in cx.fs.glob(unknown, "*_recording-*_physio.tsv.gz") {
        stems.insert(name(&p).strip_suffix(".tsv.gz").unwrap().to_string());
    }
    for p in cx.fs.glob(unknown, "*_recording-*_physio.json") {
        stems.insert(name(&p).strip_suffix(".json").unwrap().to_string());
    }
    if stems.is_empty() {
        return Ok(0);
    }
    let explicit_subj = explicit_subject(cx);
    let mut proto_subjects: HashMap<String, BTreeSet<(String, Option<String>)>> = HashMap::new();
    for r in rows {
        let stem = r.get("OutputStem").replace('\\', "/");
        let base = name(&stem);
        let Some(m) = LEADING_SN_RE.captures(base) else {
            continue;
        };
        let pid_tok = heudiconv_subject_token(r.get("PatientID"));
        if pid_tok.is_empty() {
            continue;
        }
        let ses = explicit_session(cx, rows, r);
        proto_subjects
            .entry(m[1].to_string())
            .or_default()
            .insert((pid_tok, ses));
    }
    let mut moved = 0;
    for stem in stems {
        if labels_not_for(cx, &join(unknown, &stem)) {
            continue;
        }
        let Some(m) = PHYSIO_STEM_RE.captures(&stem) else {
            continue;
        };
        let key = physio_match_key(&stem);
        let Some(subs) = proto_subjects.get(&m["proto"]).filter(|s| s.len() == 1) else {
            continue;
        };
        let (pid_tok, ses) = subs.iter().next().unwrap();
        let subj = explicit_subj.as_deref().unwrap_or(pid_tok.as_str());
        if subj.is_empty() || ses.as_deref() == Some("") {
            continue;
        }
        let mut scope = join(root, &format!("sub-{subj}"));
        if let Some(s) = ses {
            scope = join(&scope, &format!("ses-{s}"));
        }
        if !cx.fs.is_dir(&scope) {
            continue;
        }
        let mut bases = BTreeSet::new();
        let mut bolds = cx.fs.rglob(&scope, "*_bold.nii.gz");
        bolds.extend(cx.fs.rglob(&scope, "*_bold.nii"));
        for nii in bolds {
            let bstem = nii_stem(name(&nii));
            if physio_match_key(bstem) != key {
                continue;
            }
            let base = ECHO_TOKEN_RE.replace_all(bstem, "");
            let base = base.strip_suffix("_bold").unwrap_or(&base).to_string();
            bases.insert((parent(&nii).to_string(), base));
        }
        if bases.len() != 1 {
            continue;
        }
        let (dir, base) = bases.into_iter().next().unwrap();
        let dst = join(&dir, &format!("{base}_recording-{}_physio", &m["label"]));
        match move_stem_files(cx.fs, &join(unknown, &stem), &dst) {
            Ok(n) if n > 0 => moved += 1,
            Ok(_) | Err(Error::Exists(_)) => {}
            Err(e) if cx.opts.strict => return Err(e),
            Err(_) => {}
        }
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::sanitize_explicit_label;
    use crate::{Data, Op, Options, Vfs, plan};
    use std::collections::BTreeSet;

    const PROV_HDR: &str = "StudyInstanceUID\tSeriesNumber\tProtocolName\tOutputStem\tPatientID\tStudyDate\tStudyTime\n";
    const HEAD_JSON: &[u8] = br#"{"StudyInstanceUID":"2.25.123","SeriesNumber":5,"ProtocolName":"Head","BidsGuess":["anat","_T1w"]}"#;

    fn plan_with(files: &[(&str, &[u8])], opts: &Options) -> Vec<Op> {
        let mut v = Vfs::new(vec!["out".into()]);
        for &(p, b) in files {
            if p.ends_with(".nii") {
                v.add_file(p, 0, Data::Header(Vec::new()));
            } else {
                v.add_file(p, b.len() as u64, Data::Full(b.to_vec()));
            }
        }
        plan(v, opts).ops
    }

    fn dest(ops: &[Op], from: &str) -> Option<String> {
        ops.iter().find_map(|op| match op {
            Op::Rename { from: f, to } if f == from => Some(to.clone()),
            _ => None,
        })
    }

    fn opts(sub: &str, ses: &str, earlier: Option<&[&str]>) -> Options {
        Options {
            subject: Some(sub.into()),
            session: Some(ses.into()),
            earlier_unknown: earlier
                .map(|e| e.iter().map(|&s| s.to_string()).collect::<BTreeSet<_>>()),
            ..Default::default()
        }
    }

    fn run(files: &[(&str, &[u8])], sub: &str, ses: &str, from: &str) -> Option<String> {
        dest(&plan_with(files, &opts(sub, ses, None)), from)
    }

    #[test]
    fn sanitize_explicit_label_matches_dcm2niix() {
        assert_eq!(sanitize_explicit_label("Anon_01-a b"), "Anon01ab");
        assert_eq!(sanitize_explicit_label("sub-anon01"), "subanon01");
        assert_eq!(sanitize_explicit_label("ses-visit01"), "sesvisit01");
        assert_eq!(sanitize_explicit_label("../escape"), "escape");
        assert_eq!(sanitize_explicit_label("---"), "");
        let long = format!("{}XYZ123456789{}", "a".repeat(120), "b".repeat(68));
        assert_eq!(
            sanitize_explicit_label(&long),
            format!("{}XYZ", "a".repeat(120))
        );
    }

    #[test]
    fn explicit_labels_edge_cases() {
        let prov =
            format!("{PROV_HDR}2.25.123\t5\tHead\tUnknown/5_Head\tTEST123\t20240102\t120000\n");
        let base = [
            (".reproin_provenance.tsv", prov.as_bytes()),
            ("Unknown/5_Head.json", HEAD_JSON),
            ("Unknown/5_Head.nii", b""),
        ];
        for tok in ["DATE", "{date}"] {
            assert_eq!(
                run(&base, "anon01", tok, "Unknown/5_Head.nii").as_deref(),
                Some("sub-anon01/ses-20240102/anat/sub-anon01_ses-20240102_T1w.nii")
            );
        }
        assert_eq!(run(&base, "---", "visit01", "Unknown/5_Head.nii"), None);
        assert_eq!(
            run(&base, "../../etc", "../s1", "Unknown/5_Head.nii").as_deref(),
            Some("sub-etc/ses-s1/anat/sub-etc_ses-s1_T1w.nii")
        );
    }

    #[test]
    fn explicit_labels_physio_scoping_and_ambiguity() {
        // Physio with subject + session ignores a matching BOLD in ses-old
        let prov = format!(
            "{PROV_HDR}2.25.1\t5\trest_task-rest_run-1\tUnknown/5_rest_task-rest_run-1\tTEST123\t20240102\t120000\n"
        );
        let bold = br#"{"StudyInstanceUID":"2.25.1","SeriesNumber":5,"ProtocolName":"rest_task-rest_run-1","BidsGuess":["func","_bold"]}"#;
        let p_src = "Unknown/6_rest_task-rest_run-1_recording-cardiac_physio.json";
        assert_eq!(
            run(
                &[
                    (".reproin_provenance.tsv", prov.as_bytes()),
                    ("Unknown/5_rest_task-rest_run-1.json", bold),
                    ("Unknown/5_rest_task-rest_run-1.nii", b""),
                    (p_src, b"{}"),
                    (
                        "sub-anon01/ses-old/func/sub-anon01_ses-old_task-rest_run-01_bold.json",
                        b"{}"
                    ),
                    (
                        "sub-anon01/ses-old/func/sub-anon01_ses-old_task-rest_run-01_bold.nii",
                        b""
                    ),
                ],
                "anon01",
                "visit01",
                p_src,
            )
            .as_deref(),
            Some(
                "sub-anon01/ses-visit01/func/sub-anon01_ses-visit01_task-rest_run-01_recording-cardiac_physio.json"
            )
        );

        // Two PatientIDs sharing a protocol, and -ba y (no PatientID): physio stays in Unknown/
        let p2 = "Unknown/6_rest_task-rest_recording-cardiac_physio.json";
        let prov = format!(
            "{PROV_HDR}2.25.1\t5\trest_task-rest\tUnknown/5_rest_task-rest\tPAT1\t20240102\t120000\n\
             2.25.2\t15\trest_task-rest\tUnknown/15_rest_task-rest\tPAT2\t20240102\t120000\n"
        );
        let s1 = br#"{"StudyInstanceUID":"2.25.1","SeriesNumber":5,"ProtocolName":"rest_task-rest","BidsGuess":["func","_bold"]}"#;
        assert_eq!(
            run(
                &[
                    (".reproin_provenance.tsv", prov.as_bytes()),
                    ("Unknown/5_rest_task-rest.json", s1),
                    ("Unknown/5_rest_task-rest.nii", b""),
                    (p2, b"{}"),
                ],
                "anon01",
                "visit01",
                p2,
            ),
            None
        );
        let prov_ba_y = b"StudyInstanceUID\tSeriesNumber\tProtocolName\tSeriesDescription\tStudyDescription\tOutputStem\n\
                          2.25.1\t5\trest_task-rest\t\t\tUnknown/5_rest_task-rest\n";
        assert_eq!(
            run(
                &[
                    (".reproin_provenance.tsv", prov_ba_y),
                    (
                        "sub-anon01/ses-visit01/func/sub-anon01_ses-visit01_task-rest_bold.nii",
                        b""
                    ),
                    (p2, b"{}"),
                ],
                "anon01",
                "visit01",
                p2,
            ),
            None
        );
    }

    #[test]
    fn explicit_labels_session_inheritance_and_collision() {
        let t2 = br#"{"StudyInstanceUID":"2.25.123","SeriesNumber":5,"ProtocolName":"Head","BidsGuess":["anat","_T2w"]}"#;
        for (proto, ses_out) in [
            ("anat-T1w_ses-pre", "pre"),
            ("anat-T1w_ses-DATE", "20240102"),
            ("anat-T1w_ses-{date}", "20240102"),
            ("anat-T1w_ses-pre-01", "pre01"),
        ] {
            let stem = format!("sub-anon01/ses-{ses_out}/anat/sub-anon01_ses-{ses_out}_T1w");
            let prov = format!(
                "{PROV_HDR}2.25.123\t1\t{proto}\t{stem}\tTEST123\t20240102\t120000\n\
                 2.25.123\t5\tHead\tUnknown/5_Head\tTEST123\t20240102\t120000\n"
            );
            assert_eq!(
                run(
                    &[
                        (".reproin_provenance.tsv", prov.as_bytes()),
                        (&format!("{stem}.json"), b"{}"),
                        (&format!("{stem}.nii"), b""),
                        ("Unknown/5_Head.json", t2),
                        ("Unknown/5_Head.nii", b""),
                    ],
                    "anon01",
                    "visit01",
                    "Unknown/5_Head.nii",
                )
                .as_deref(),
                Some(
                    format!("sub-anon01/ses-{ses_out}/anat/sub-anon01_ses-{ses_out}_T2w.nii")
                        .as_str()
                )
            );
        }
        // All-Unknown with session-first protocol name uses explicit visit01 (incl. WASM repeated header)
        let prov = format!(
            "{PROV_HDR}2.25.123\t2\tses-pre_task-x_bold\tUnknown/2_ses-pre_task-x_bold\tTEST123\t20240102\t120000\n\
             {PROV_HDR}2.25.123\t5\tHead\tUnknown/5_Head\tTEST123\t20240102\t120000\n"
        );
        assert_eq!(
            run(
                &[
                    (".reproin_provenance.tsv", prov.as_bytes()),
                    ("Unknown/5_Head.json", t2),
                    ("Unknown/5_Head.nii", b""),
                ],
                "anon01",
                "visit01",
                "Unknown/5_Head.nii",
            )
            .as_deref(),
            Some("sub-anon01/ses-visit01/anat/sub-anon01_ses-visit01_T2w.nii")
        );
        // Study with named series in two sessions uses explicit visit01
        let prov = format!(
            "{PROV_HDR}2.25.123\t1\tanat-T1w_ses-a\tsub-anon01/ses-a/anat/sub-anon01_ses-a_T1w\tTEST123\t20240102\t120000\n\
             2.25.123\t2\tanat-T1w_ses-b\tsub-anon01/ses-b/anat/sub-anon01_ses-b_T1w\tTEST123\t20240102\t120000\n\
             2.25.123\t5\tHead\tUnknown/5_Head\tTEST123\t20240102\t120000\n"
        );
        assert_eq!(
            run(
                &[
                    (".reproin_provenance.tsv", prov.as_bytes()),
                    ("Unknown/5_Head.json", t2),
                    ("Unknown/5_Head.nii", b""),
                ],
                "anon01",
                "visit01",
                "Unknown/5_Head.nii",
            )
            .as_deref(),
            Some("sub-anon01/ses-visit01/anat/sub-anon01_ses-visit01_T2w.nii")
        );
        // Collision with existing series in target folder gets run-01
        let prov =
            format!("{PROV_HDR}2.25.123\t5\tHead\tUnknown/5_Head\tTEST123\t20240102\t120000\n");
        assert_eq!(
            run(
                &[
                    (".reproin_provenance.tsv", prov.as_bytes()),
                    ("Unknown/5_Head.json", HEAD_JSON),
                    ("Unknown/5_Head.nii", b""),
                    (
                        "sub-Anon01ab/ses-vis01xy/anat/sub-Anon01ab_ses-vis01xy_T1w.json",
                        b"{}"
                    ),
                    (
                        "sub-Anon01ab/ses-vis01xy/anat/sub-Anon01ab_ses-vis01xy_T1w.nii",
                        b""
                    ),
                ],
                "Anon_01-a b",
                "vis_01-x y",
                "Unknown/5_Head.nii",
            )
            .as_deref(),
            Some("sub-Anon01ab/ses-vis01xy/anat/sub-Anon01ab_ses-vis01xy_run-01_T1w.nii")
        );
    }

    #[test]
    fn explicit_labels_earlier_unknown_and_multi_table() {
        let old_t2 = br#"{"StudyInstanceUID":"2.25.1","SeriesNumber":2,"ProtocolName":"OldT2","BidsGuess":["anat","_T2w"]}"#;
        let prov = format!(
            "{PROV_HDR}2.25.1\t2\tOldT2\tUnknown/2_OldT2\tPATA\t20240101\t\n\
             2.25.1\t3\trest_task-rest\tUnknown/3_rest_task-rest\tPATA\t20240101\t100000\n\
             2.25.123\t5\tHead\tUnknown/5_Head\tPATB\t20240102\t120000\n"
        );
        let files = [
            (".reproin_provenance.tsv", prov.as_bytes()),
            ("Unknown/2_OldT2.json", old_t2),
            ("Unknown/2_OldT2.nii", b""),
            (
                "Unknown/4_rest_task-rest_recording-cardiac_physio.json",
                b"{}",
            ),
            (
                "sub-anonB/ses-new/func/sub-anonB_ses-new_task-rest_bold.nii",
                b"",
            ),
            ("Unknown/5_Head.json", HEAD_JSON),
            ("Unknown/5_Head.nii", b""),
        ];
        // A's leftover image & physio skipped while B is rescued; same stem in another folder does NOT block B
        let ops = plan_with(
            &files,
            &opts(
                "anonB",
                "new",
                Some(&[
                    "Unknown/2_OldT2.json",
                    "Unknown/4_rest_task-rest_recording-cardiac_physio.json",
                    "Study/Unknown/5_Head.json",
                ]),
            ),
        );
        assert_eq!(dest(&ops, "Unknown/2_OldT2.nii"), None);
        assert_eq!(
            dest(
                &ops,
                "Unknown/4_rest_task-rest_recording-cardiac_physio.json"
            ),
            None
        );
        assert_eq!(
            dest(&ops, "Unknown/5_Head.nii").as_deref(),
            Some("sub-anonB/ses-new/anat/sub-anonB_ses-new_T1w.nii")
        );

        // Companion-only earlier entry (Unknown/5_Head.nii) blocks the whole stem
        let ops = plan_with(&files, &opts("anonB", "new", Some(&["Unknown/5_Head.nii"])));
        assert_eq!(dest(&ops, "Unknown/5_Head.nii"), None);

        // Root collapse shortens Study/Unknown/* -> Unknown/*; earlier file still skipped
        let prov_c = format!(
            "{PROV_HDR}2.25.123\t2\tOldT2\tUnknown/2_OldT2\tTEST123\t20240102\t120000\n\
             2.25.123\t5\tHead\tUnknown/5_Head\tTEST123\t20240102\t120000\n"
        );
        let old_t2_c = br#"{"StudyInstanceUID":"2.25.123","SeriesNumber":2,"ProtocolName":"OldT2","BidsGuess":["anat","_T2w"]}"#;
        let ops = plan_with(
            &[
                ("Study/.reproin_provenance.tsv", prov_c.as_bytes()),
                ("Study/Unknown/2_OldT2.json", old_t2_c),
                ("Study/Unknown/2_OldT2.nii", b""),
                ("Study/Unknown/5_Head.json", HEAD_JSON),
                ("Study/Unknown/5_Head.nii", b""),
            ],
            &opts("anonB", "new", Some(&["Study/Unknown/2_OldT2.nii"])),
        );
        assert_eq!(dest(&ops, "Unknown/2_OldT2.nii"), None);
        assert_eq!(
            dest(&ops, "Unknown/5_Head.nii").as_deref(),
            Some("sub-anonB/ses-new/anat/sub-anonB_ses-new_T1w.nii")
        );

        // earlier_unknown == None: two PatientIDs in one table, across two tables, or PAT-1 vs PAT1
        assert_eq!(run(&files, "anonB", "new", "Unknown/5_Head.nii"), None);
        let pa = format!("{PROV_HDR}2.25.1\t2\tOldT2\tUnknown/2_OldT2\tPATA\t20240101\t100000\n");
        let pb = format!("{PROV_HDR}2.25.123\t5\tHead\tUnknown/5_Head\tPATB\t20240102\t120000\n");
        assert_eq!(
            run(
                &[
                    ("A/.reproin_provenance.tsv", pa.as_bytes()),
                    ("A/Unknown/2_OldT2.json", old_t2),
                    ("A/Unknown/2_OldT2.nii", b""),
                    ("B/.reproin_provenance.tsv", pb.as_bytes()),
                    ("B/Unknown/5_Head.json", HEAD_JSON),
                    ("B/Unknown/5_Head.nii", b""),
                ],
                "anonB",
                "new",
                "B/Unknown/5_Head.nii",
            ),
            None
        );
        let pdash = format!(
            "{PROV_HDR}2.25.1\t2\tOldT2\tUnknown/2_OldT2\tPAT-1\t20240101\t100000\n\
             2.25.123\t5\tHead\tUnknown/5_Head\tPAT1\t20240102\t120000\n"
        );
        assert_eq!(
            run(
                &[
                    (".reproin_provenance.tsv", pdash.as_bytes()),
                    ("Unknown/5_Head.json", HEAD_JSON),
                    ("Unknown/5_Head.nii", b""),
                ],
                "anonB",
                "new",
                "Unknown/5_Head.nii",
            ),
            None
        );
    }
}
