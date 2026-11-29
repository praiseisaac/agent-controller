//! `select`: choose an option of a native `<select>` in-band.
//!
//! A native `<select>`'s option list is drawn by the browser, outside the page:
//! a click opens it, but nothing in the DOM or the accessibility snapshot can
//! then pick from it. So `select` never opens it. It reads the element's
//! options, picks one here ([`pick`], plain Rust, tested without a browser),
//! then sets it by index and fires `input` and `change` (bubbling), as the
//! browser does after a person's pick. Frameworks that listen for `change`
//! (React's `onChange` on a select among them) see it as a person's choice.

use serde::Deserialize;

/// One `<option>` as the page reports it.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Opt {
    pub value: String,
    pub label: String,
    #[serde(default)]
    pub disabled: bool,
}

/// What [`read_js`] returns: the select's options and whether it is `multiple`.
#[derive(Debug, Clone, Deserialize)]
pub struct Read {
    pub options: Vec<Opt>,
    #[serde(default)]
    pub multiple: bool,
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The index of the option `choice` names, tried in order: its exact value, its
/// exact label (whitespace collapsed), then either one ignoring case. A choice
/// that matches several options case-insensitively, with no exact match, is
/// ambiguous and refused. A disabled option is refused, as a person cannot
/// pick one either.
pub fn pick(options: &[Opt], choice: &str) -> Result<usize, String> {
    let want = norm(choice);
    let lower = want.to_lowercase();
    let tiers: [&dyn Fn(&Opt) -> bool; 3] =
        [&|o| o.value == choice, &|o| norm(&o.label) == want, &|o| {
            o.value.to_lowercase() == lower || norm(&o.label).to_lowercase() == lower
        }];
    for (tier, matches) in tiers.iter().enumerate() {
        let hits: Vec<usize> = (0..options.len())
            .filter(|i| matches(&options[*i]))
            .collect();
        let Some(&first) = hits.first() else { continue };
        if tier == 2 && hits.len() > 1 {
            return Err(format!(
                "\"{choice}\" matches {} options ({}); name one exactly",
                hits.len(),
                hits.iter()
                    .map(|i| describe(&options[*i]))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let o = &options[first];
        if o.disabled {
            return Err(format!("option {} is disabled", describe(o)));
        }
        return Ok(first);
    }
    Err(format!(
        "no option \"{choice}\"; the options are: {}",
        list(options)
    ))
}

/// `"Dark" (value dark)`, or just `"Dark"` when the value is the label.
pub fn describe(o: &Opt) -> String {
    let label = norm(&o.label);
    if label == o.value {
        format!("\"{label}\"")
    } else {
        format!("\"{label}\" (value {})", o.value)
    }
}

/// The options in words, at most 20, for an error.
pub fn list(options: &[Opt]) -> String {
    if options.is_empty() {
        return "none".to_string();
    }
    let mut out: Vec<String> = options.iter().take(20).map(describe).collect();
    if options.len() > 20 {
        out.push(format!("… {} more", options.len() - 20));
    }
    out.join(", ")
}

/// JS reading the options of the `<select>` that `find` (an expression that
/// yields the element or throws) names. A `<label>` naming a select reads that
/// select. Anything else throws, naming what it is.
pub fn read_js(find: &str) -> String {
    format!(
        "(() => {{ const el = {SELECT_OF}({find}); return {{ multiple: !!el.multiple, options: [...el.options].map(o => ({{ value: o.value, label: (o.label || o.text || '').trim(), disabled: !!(o.disabled || (o.parentElement && o.parentElement.tagName === 'OPTGROUP' && o.parentElement.disabled)) }})) }}; }})()"
    )
}

/// JS choosing option `index` of that `<select>`, then firing `input` and
/// `change`. Returns the select's value afterwards.
pub fn choose_js(find: &str, index: usize, multiple: bool) -> String {
    let set = if multiple {
        format!("el.options[{index}].selected = true;")
    } else {
        format!("el.selectedIndex = {index};")
    };
    format!(
        "(() => {{ const el = {SELECT_OF}({find}); if (!el.options[{index}]) throw new Error('the options changed: no option {index}'); el.scrollIntoView({{block:'center'}}); if (el.focus) try {{ el.focus(); }} catch (e) {{}} {set} el.dispatchEvent(new Event('input', {{ bubbles: true }})); el.dispatchEvent(new Event('change', {{ bubbles: true }})); return el.value; }})()"
    )
}

/// The element itself when it is a `<select>`, a `<label>`'s control when that
/// is one, else an error naming what was found.
const SELECT_OF: &str = "((e) => { const s = (e && e.tagName === 'LABEL' && e.control) ? e.control : e; if (!s || s.tagName !== 'SELECT') throw new Error('not a <select>: ' + (s ? '<' + s.tagName.toLowerCase() + '>' : 'nothing')); return s; })";

#[cfg(test)]
mod tests {
    use super::*;

    fn o(value: &str, label: &str) -> Opt {
        Opt {
            value: value.into(),
            label: label.into(),
            disabled: false,
        }
    }

    fn themes() -> Vec<Opt> {
        vec![
            o("system", "System"),
            o("light", "Light"),
            o("dark", "Dark  mode"),
        ]
    }

    #[test]
    fn a_choice_names_an_option_by_value_then_label_then_either_ignoring_case() {
        let t = themes();
        assert_eq!(pick(&t, "dark"), Ok(2));
        assert_eq!(pick(&t, "Dark mode"), Ok(2), "label, whitespace collapsed");
        assert_eq!(pick(&t, "LIGHT"), Ok(1));
        assert_eq!(pick(&t, "dark MODE"), Ok(2));
    }

    #[test]
    fn an_exact_value_wins_over_another_options_label() {
        // value "b" on the first, label "b" on the second: the value is exact first
        let t = vec![o("b", "Alpha"), o("x", "b")];
        assert_eq!(pick(&t, "b"), Ok(0));
        assert_eq!(pick(&t, "Alpha"), Ok(0));
    }

    #[test]
    fn an_ambiguous_case_insensitive_choice_is_refused() {
        let t = vec![o("one", "Red"), o("two", "RED")];
        assert_eq!(pick(&t, "Red"), Ok(0), "exact label");
        let e = pick(&t, "red").unwrap_err();
        assert!(e.contains("matches 2 options"), "{e}");
    }

    #[test]
    fn a_missing_choice_lists_the_options_and_a_disabled_one_is_refused() {
        let e = pick(&themes(), "sepia").unwrap_err();
        assert_eq!(
            e,
            "no option \"sepia\"; the options are: \"System\" (value system), \"Light\" (value light), \"Dark mode\" (value dark)"
        );
        let mut t = themes();
        t[1].disabled = true;
        assert_eq!(
            pick(&t, "light").unwrap_err(),
            "option \"Light\" (value light) is disabled"
        );
        assert_eq!(
            pick(&[], "x").unwrap_err(),
            "no option \"x\"; the options are: none"
        );
    }

    #[test]
    fn a_long_list_is_cut_at_twenty() {
        let t: Vec<Opt> = (0..25).map(|i| o(&i.to_string(), &i.to_string())).collect();
        let l = list(&t);
        assert!(l.starts_with("\"0\", \"1\""));
        assert!(l.ends_with("\"19\", … 5 more"), "{l}");
    }

    #[test]
    fn the_page_reports_options_as_read_parses_them() {
        let r: Read = serde_json::from_str(
            r#"{"multiple":false,"options":[{"value":"a","label":"A","disabled":true},{"value":"b","label":"B"}]}"#,
        )
        .unwrap();
        assert!(!r.multiple);
        assert_eq!(r.options[1], o("b", "B"));
        assert!(r.options[0].disabled);
    }

    #[test]
    fn choosing_sets_the_index_and_fires_input_then_change() {
        let one = choose_js("document.querySelector('#t')", 2, false);
        assert!(one.contains("el.selectedIndex = 2;"));
        let input = one.find("new Event('input'").unwrap();
        let change = one.find("new Event('change'").unwrap();
        assert!(input < change);
        assert!(one.contains("bubbles: true"));
        let many = choose_js("x", 1, true);
        assert!(many.contains("el.options[1].selected = true;"));
        assert!(!many.contains("selectedIndex"));
        // the popup is never opened: no click, no mouse event
        assert!(!one.contains("click") && !one.contains("mouse"));
        assert!(read_js("x").contains("not a <select>"));
    }
}
