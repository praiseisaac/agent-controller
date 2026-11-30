//! A click in a page as script events, for the browser backends with no
//! trusted input path (firefox, safari). chrome clicks with real mouse input
//! (`Input.dispatchMouseEvent`) instead, so its events are `isTrusted`.
//!
//! `el.click()` exists only on HTML elements: an SVG `<path>` or `<circle>`
//! has none, so a click on one threw "el.click is not a function". Instead a
//! click is the sequence a person's press makes: `pointerdown`, `mousedown`,
//! `pointerup`, `mouseup`, `click`, each bubbling and composed (so they cross
//! shadow roots), at the element's centre. HTML and SVG elements alike take
//! it, and a dispatched `click` still runs an element's activation (a link is
//! followed, a checkbox toggled, a form submitted).
//!
//! As in a browser, a `pointerdown` whose listener calls `preventDefault()`
//! suppresses `mousedown` and `mouseup`; the `click` still fires.

/// A JS function expression `(el, x, y) => void`: the press sequence on `el`,
/// with `clientX/Y` at `(x, y)`.
pub fn click_at_js() -> &'static str {
    "((el, x, y) => { const base = { bubbles: true, cancelable: true, composed: true, view: window, clientX: x, clientY: y, screenX: x, screenY: y, button: 0, detail: 1 }; const P = typeof PointerEvent === 'function' ? PointerEvent : MouseEvent; const ptr = (type, buttons) => new P(type, Object.assign({ pointerId: 1, pointerType: 'mouse', isPrimary: true, buttons: buttons }, base)); const mouse = (type, buttons) => new MouseEvent(type, Object.assign({ buttons: buttons }, base)); const compat = el.dispatchEvent(ptr('pointerdown', 1)); if (compat) el.dispatchEvent(mouse('mousedown', 1)); el.dispatchEvent(ptr('pointerup', 0)); if (compat) el.dispatchEvent(mouse('mouseup', 0)); el.dispatchEvent(mouse('click', 0)); })"
}

/// A JS function expression `(el) => void`: the press sequence on `el` at the
/// centre of its box. The caller scrolls it into view first.
pub fn click_el_js() -> String {
    format!(
        "((el) => {{ const r = el.getBoundingClientRect(); {at}(el, r.left + r.width / 2, r.top + r.height / 2); }})",
        at = click_at_js()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_is_the_press_sequence_in_order_not_el_click() {
        let js = click_el_js();
        let order = [
            "'pointerdown'",
            "'mousedown'",
            "'pointerup'",
            "'mouseup'",
            "'click'",
        ];
        let at: Vec<usize> = order
            .iter()
            .map(|e| js.find(e).unwrap_or_else(|| panic!("{e} missing")))
            .collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "out of order: {at:?}");
        assert!(
            !js.contains(".click()"),
            "el.click() is HTML-only: an SVG element has none"
        );
        for k in [
            "bubbles: true",
            "composed: true",
            "cancelable: true",
            "clientX: x",
            "clientY: y",
        ] {
            assert!(js.contains(k), "{k}");
        }
        assert!(
            js.contains("r.left + r.width / 2") && js.contains("r.top + r.height / 2"),
            "the centre"
        );
    }

    #[test]
    fn a_cancelled_pointerdown_drops_the_mouse_compat_events_but_not_click() {
        let js = click_at_js();
        assert!(js.contains("if (compat) el.dispatchEvent(mouse('mousedown'"));
        assert!(js.contains("if (compat) el.dispatchEvent(mouse('mouseup'"));
        assert!(js.contains("; el.dispatchEvent(mouse('click', 0));"));
    }
}
