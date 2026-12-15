use super::oxc_typescript::Check;
use crate::diagnostic::Diagnostic;
use crate::rules::test_helpers::run_rule;

fn run(src: &str) -> Vec<Diagnostic> {
    run_rule(&Check, src, "x.test.ts")
}

#[test]
fn flags_cold_starts_in_test_body() {
    let src = r#"import { chromium } from "playwright";
import { firefox, webkit, chromium as c } from "@playwright/test";
import puppeteer from "puppeteer";
import { Miniflare } from "miniflare";
import { unstable_dev } from "wrangler";
import { spawn, fork } from "node:child_process";
import { execa } from "execa";
test("a", async () => { const b = await chromium.launch(); await b.close() })
it("b", async () => {
  await firefox.launch();
  await webkit.launch();
});
test.concurrent("c", async () => { await c.launch(); await puppeteer.launch(); });
it("a", () => { const mf = new Miniflare({ script: "" }) })
it.concurrent("d", async () => { const worker = await unstable_dev("src/index.ts"); });
it("a", async () => { const p = spawn("node", ["server.js"]); await ready(p); p.kill() })
test("e", async () => {
  const child = fork("server.js");
  const srv = execa("srv");
  child.kill();
  srv.kill();
});
"#;
    let diagnostics = run(src);
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(
        lines,
        [8, 10, 11, 13, 13, 14, 15, 16, 18, 19],
        "{diagnostics:?}"
    );
    assert!(
        diagnostics[0].message.contains("beforeAll"),
        "{diagnostics:?}"
    );
}

#[test]
fn silent_on_shared_setup_one_shot_and_foreign_callees() {
    let src = r#"import { chromium } from "playwright";
import { Miniflare, Response } from "miniflare";
import { unstable_dev, unstable_startWorker } from "wrangler";
import { spawn } from "node:child_process";
import { execa } from "execa";
const shared = await chromium.launch();
beforeAll(async () => { const b = await chromium.launch(); const mf = new Miniflare({}); });
beforeEach(async () => { const w = await unstable_dev("src/index.ts"); });
describe("suite", () => { const p = spawn("node", ["server.js"]); p.kill(); });
test.beforeAll(async () => { const b = await chromium.launch(); });
test.describe("s", () => { const p = spawn("node", ["s.js"]); p.kill(); });
export async function globalSetup() { const b = await chromium.launch(); await b.close(); }
it("a", async () => { await execa("my-cli", ["--help"]) })
it("b", async () => { const p = spawn("node", ["build.js"]); await done(p); })
it("c", async () => {
  const chromium = { launch: () => 1 };
  chromium.launch();
  const r = new Response("ok");
  await unstable_startWorker({});
});
"#;
    let foreign_spawn = r#"import { spawn } from "./spawn";
test("d", () => { const p = spawn("x"); p.kill(); });
"#;
    for source in [src, foreign_spawn] {
        let diagnostics = run(source);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }
}
