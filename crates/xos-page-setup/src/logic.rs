use xos_playbook::host::{ApplyKind, Check, Preflight, RunResult};
use xos_playbook::{FeaturePage, PageKind, PlaybookConf};

pub fn initial_selection(conf: &PlaybookConf) -> Vec<String> {
    xos_playbook::default_options(conf)
}

pub fn is_selected(selection: &[String], name: &str) -> bool {
    selection.iter().any(|s| s == name)
}

pub fn radio_index(page: &FeaturePage, selection: &[String]) -> Option<usize> {
    page.options
        .iter()
        .position(|o| is_selected(selection, &o.name))
        .or_else(|| {
            page.default_option
                .as_ref()
                .and_then(|d| page.options.iter().position(|o| &o.name == d))
        })
        .or(if page.options.is_empty() { None } else { Some(0) })
}

pub fn select_radio(conf: &PlaybookConf, selection: &mut Vec<String>, page: usize, option: usize) {
    let Some(p) = conf.pages.get(page) else { return };
    let Some(chosen) = p.options.get(option) else { return };
    if p.kind == PageKind::Checkbox {
        return;
    }
    selection.retain(|s| !p.options.iter().any(|o| &o.name == s));
    selection.push(chosen.name.clone());
}

pub fn set_checkbox(conf: &PlaybookConf, selection: &mut Vec<String>, page: usize, option: usize, on: bool) {
    let Some(p) = conf.pages.get(page) else { return };
    let Some(opt) = p.options.get(option) else { return };
    if p.kind != PageKind::Checkbox {
        return;
    }
    selection.retain(|s| s != &opt.name);
    if on {
        selection.push(opt.name.clone());
    }
}

pub fn ordered_options(conf: &PlaybookConf, selection: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for page in &conf.pages {
        match page.kind {
            PageKind::Checkbox => {
                out.extend(
                    page.options
                        .iter()
                        .filter(|o| is_selected(selection, &o.name))
                        .map(|o| o.name.clone()),
                );
            }
            _ => {
                if let Some(i) = radio_index(page, selection) {
                    out.push(page.options[i].name.clone());
                }
            }
        }
    }
    out
}

pub fn group_title(index: usize) -> String {
    format!("Option group {}", index + 1)
}

pub fn parse_option_id(id: &str) -> Option<(usize, Option<usize>)> {
    let rest = id.strip_prefix("opt")?;
    match rest.split_once('.') {
        Some((p, o)) => Some((p.parse().ok()?, Some(o.parse().ok()?))),
        None => Some((rest.parse().ok()?, None)),
    }
}

pub fn button_label(kind: ApplyKind) -> &'static str {
    match kind {
        ApplyKind::Install => "Install",
        ApplyKind::Upgrade => "Upgrade",
        ApplyKind::RunAgain => "Run again",
    }
}

pub fn kind_verb(kind: ApplyKind) -> &'static str {
    match kind {
        ApplyKind::Install => "install XOS",
        ApplyKind::Upgrade => "upgrade XOS to this playbook version",
        ApplyKind::RunAgain => "run the same playbook version again",
    }
}

pub fn failing_check(preflight: &Preflight) -> Option<&Check> {
    preflight.checks.iter().find(|c| !c.ok)
}

pub fn block_reason(preflight: Option<&Preflight>, conf_loaded: bool, running: bool) -> Option<String> {
    if running {
        return Some("A run is in progress.".to_string());
    }
    if !conf_loaded {
        return Some("No playbook is loaded.".to_string());
    }
    let Some(p) = preflight else {
        return Some("Requirements have not been checked yet.".to_string());
    };
    if p.passed(false) {
        return None;
    }
    let first = failing_check(p)?;
    let more = p.checks.iter().filter(|c| !c.ok).count() - 1;
    let mut text = if first.detail.is_empty() {
        first.label.clone()
    } else {
        format!("{}: {}", first.label, first.detail)
    };
    if more > 0 {
        text.push_str(&format!(" (+{} more)", more));
    }
    Some(format!("Install is disabled until the requirements are met. {}", text))
}

pub fn fraction(done: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0) as f32
    }
}

pub fn result_line(result: RunResult) -> String {
    format!("XOS Setup: {}", result.label())
}

pub fn incomplete(installed: bool, has_state_record: bool, last: Option<RunResult>, last_run_newest: bool) -> bool {
    installed
        && !has_state_record
        && last_run_newest
        && matches!(last, Some(RunResult::Cancelled) | Some(RunResult::Failed))
}

pub fn source_label(version: &str, file: Option<&str>) -> String {
    match file {
        None => format!("Built-in playbook v{}", version),
        Some(name) => format!("Loaded file: {} (playbook v{})", name, version),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xos_playbook::host::CheckId;

    fn conf() -> PlaybookConf {
        xos_playbook::embedded_conf().expect("embedded playbook.conf")
    }

    fn check(id: CheckId, ok: bool, detail: &str) -> Check {
        Check { id, label: "Requirement".to_string(), ok, detail: detail.to_string() }
    }

    #[test]
    fn shipped_conf_has_seven_groups() {
        assert_eq!(conf().pages.len(), 7);
    }

    #[test]
    fn default_selection_matches_engine_defaults() {
        let c = conf();
        let sel = initial_selection(&c);
        assert_eq!(sel, xos_playbook::default_options(&c));
        assert_eq!(ordered_options(&c, &sel), xos_playbook::default_options(&c));
    }

    #[test]
    fn radio_selection_replaces_group_member() {
        let c = conf();
        let mut sel = initial_selection(&c);
        assert_eq!(radio_index(&c.pages[0], &sel), Some(0));
        select_radio(&c, &mut sel, 0, 1);
        assert_eq!(radio_index(&c.pages[0], &sel), Some(1));
        assert!(is_selected(&sel, "enable-defender"));
        assert!(!is_selected(&sel, "disable-defender"));
        let ordered = ordered_options(&c, &sel);
        assert_eq!(ordered[0], "enable-defender");
        assert_eq!(ordered.len(), xos_playbook::default_options(&c).len());
    }

    #[test]
    fn checkbox_toggle_keeps_page_order() {
        let c = conf();
        let mut sel = initial_selection(&c);
        set_checkbox(&c, &mut sel, 6, 1, true);
        assert!(is_selected(&sel, "remove-xbox"));
        let ordered = ordered_options(&c, &sel);
        let photos = ordered.iter().position(|n| n == "remove-photos").unwrap();
        let xbox = ordered.iter().position(|n| n == "remove-xbox").unwrap();
        let ai = ordered.iter().position(|n| n == "remove-ai").unwrap();
        assert!(photos < xbox && xbox < ai);
        set_checkbox(&c, &mut sel, 6, 1, false);
        assert!(!is_selected(&sel, "remove-xbox"));
        assert_eq!(ordered_options(&c, &sel), xos_playbook::default_options(&c));
    }

    #[test]
    fn wrong_kind_events_are_ignored() {
        let c = conf();
        let mut sel = initial_selection(&c);
        set_checkbox(&c, &mut sel, 0, 1, true);
        select_radio(&c, &mut sel, 6, 0);
        assert_eq!(sel, xos_playbook::default_options(&c));
    }

    #[test]
    fn option_ids_round_trip() {
        assert_eq!(parse_option_id("opt3"), Some((3, None)));
        assert_eq!(parse_option_id("opt6.2"), Some((6, Some(2))));
        assert_eq!(parse_option_id("restart"), None);
        assert_eq!(parse_option_id("optx"), None);
    }

    #[test]
    fn incomplete_only_after_an_unfinished_run() {
        assert!(incomplete(true, false, Some(RunResult::Cancelled), true));
        assert!(incomplete(true, false, Some(RunResult::Failed), true));
        assert!(!incomplete(true, true, Some(RunResult::Cancelled), true));
        assert!(!incomplete(true, false, None, true));
        assert!(!incomplete(true, false, Some(RunResult::Complete), true));
        assert!(!incomplete(false, false, Some(RunResult::Cancelled), true));
        assert!(!incomplete(true, false, Some(RunResult::Cancelled), false));
    }

    #[test]
    fn button_labels() {
        assert_eq!(button_label(ApplyKind::Install), "Install");
        assert_eq!(button_label(ApplyKind::Upgrade), "Upgrade");
        assert_eq!(button_label(ApplyKind::RunAgain), "Run again");
    }

    #[test]
    fn install_block_reasons() {
        let ok = Preflight { checks: vec![check(CheckId::Administrator, true, "")] };
        assert_eq!(block_reason(Some(&ok), true, false), None);
        assert!(block_reason(Some(&ok), true, true).is_some());
        assert!(block_reason(Some(&ok), false, false).is_some());
        assert!(block_reason(None, true, false).is_some());
        let bad = Preflight {
            checks: vec![
                check(CheckId::DefenderToggled, false, "Real-time protection is on"),
                check(CheckId::NoAntivirus, false, "Another antivirus"),
            ],
        };
        let reason = block_reason(Some(&bad), true, false).unwrap();
        assert!(reason.contains("Real-time protection is on"));
        assert!(reason.contains("+1 more"));
    }

    #[test]
    fn progress_fraction() {
        assert_eq!(fraction(0, 0), 0.0);
        assert_eq!(fraction(5, 10), 0.5);
        assert_eq!(fraction(20, 10), 1.0);
    }

    #[test]
    fn labels() {
        assert_eq!(source_label("0.819", None), "Built-in playbook v0.819");
        assert_eq!(
            source_label("0.820", Some("x.apbx")),
            "Loaded file: x.apbx (playbook v0.820)"
        );
        assert_eq!(result_line(RunResult::Complete), "XOS Setup: Playbook complete");
    }
}
