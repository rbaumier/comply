use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn flags_number_inputs_holding_digit_codes() {
    let cases: Vec<(&str, String)> = [
        "one-time-code",
        "cc-number",
        "cc-csc",
        "cc-exp",
        "cc-exp-month",
        "cc-exp-year",
        "postal-code",
        "tel",
        "tel-national",
        "tel-local",
    ]
    .iter()
    .map(|token| {
        (
            "x.tsx",
            format!(r#"<input type="number" autoComplete="{token}" />"#),
        )
    })
    .chain(
        [
            ("x.tsx", r#"<input type="number" autocomplete="tel" />"#),
            (
                "x.tsx",
                r#"<input type="number" autoComplete="shipping postal-code" />"#,
            ),
            ("x.tsx", r#"<input type="number" minlength={4} />"#),
            ("x.tsx", r#"<input type="number" pattern="[0-9]*" />"#),
            (
                "x.tsx",
                r#"<input type="number" autoComplete="one-time-code" maxLength={6} />"#,
            ),
            ("x.tsx", r#"<input type="NUMBER" maxLength={4} />"#),
            (
                "x.js",
                r#"const a = <input type="number" maxLength={4} />;"#,
            ),
            ("x.jsx", r#"<input type="number" maxLength={4} />"#),
        ]
        .map(|(path, src)| (path, src.to_string())),
    )
    .collect();
    for (path, src) in &cases {
        let diagnostics = run_rule(&Check, src, path);
        assert_eq!(diagnostics.len(), 1, "{path}: {src} -> {diagnostics:?}");
    }

    let diagnostics = run_rule(&Check, r#"<input type="number" maxLength={5} />"#, "x.tsx");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        diagnostics[0].message.contains("`maxLength`"),
        "{diagnostics:?}"
    );
    assert!(
        diagnostics[0].message.contains(r#"inputMode="numeric""#),
        "{diagnostics:?}"
    );
}

#[test]
fn allows_number_inputs_without_digit_code_evidence() {
    for src in [
        r#"<input type="number" min={1} max={10} />"#,
        r#"<input type="number" autoComplete="off" />"#,
        r#"<input type="text" inputMode="numeric" autoComplete="one-time-code" />"#,
        r#"<input type={kind} maxLength={6} />"#,
        r#"<Input type="number" maxLength={6} />"#,
    ] {
        let diagnostics = run_rule(&Check, src, "x.tsx");
        assert!(diagnostics.is_empty(), "{src} -> {diagnostics:?}");
    }
}
