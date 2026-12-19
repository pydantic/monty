//! ES modules against an in-memory host: the engine resolves each specifier
//! and asks for the file with an OS `ReadText`, as a host with mounts answers.

use std::collections::BTreeMap;

use monty_ecma::{JsDump, JsProgress, JsRepl, JsSessionRef, JsSuspension, JsSuspensionKind, dump};
use monty_types::{
    ExcType, ExtFunctionResult, MontyException, MontyObject, NamedValues, OsFunctionCall, PrintWriter, ResourceLimits,
};

/// A host serving files from a map and recording each path the engine asked for.
struct Host {
    files: BTreeMap<&'static str, &'static str>,
    reads: Vec<String>,
}

impl Host {
    fn new(files: &[(&'static str, &'static str)]) -> Self {
        Self {
            files: files.iter().copied().collect(),
            reads: Vec::new(),
        }
    }

    /// The answer to a suspended module read.
    fn answer(&mut self, suspension: &mut JsSuspension) -> ExtFunctionResult {
        let JsSuspensionKind::OsCall {
            call: OsFunctionCall::ReadText(path),
            ..
        } = suspension.kind()
        else {
            panic!("expected a module read");
        };
        let path = path.as_str().to_owned();
        self.reads.push(path.clone());
        match self.files.get(path.as_str()) {
            Some(text) => ExtFunctionResult::Return(MontyObject::string(*text)),
            None => ExtFunctionResult::Error(MontyException::new(
                ExcType::FileNotFoundError,
                Some(format!("No such file or directory: '{path}'")),
            )),
        }
    }

    /// Feeds `code`, serving module reads until the feed ends.
    fn feed(&mut self, repl: JsRepl, code: &str) -> (JsRepl, Result<MontyObject, MontyException>) {
        let progress = repl.feed(code, &NamedValues::new(), PrintWriter::Disabled);
        self.finish(progress)
    }

    fn finish(&mut self, mut progress: JsProgress) -> (JsRepl, Result<MontyObject, MontyException>) {
        loop {
            progress = match progress {
                JsProgress::Complete { repl, value } => return (repl, Ok(value)),
                JsProgress::Failed { repl, error } => return (repl, Err(error)),
                JsProgress::Suspended(mut suspension) => {
                    let answer = self.answer(&mut suspension);
                    suspension.resume_call(answer, PrintWriter::Disabled)
                }
            };
        }
    }
}

fn session(script_name: &str) -> JsRepl {
    JsRepl::new(script_name, ResourceLimits::default()).expect("session")
}

#[test]
fn typescript_specifiers_find_their_sources() {
    let mut host = Host::new(&[
        ("/app/util.ts", "export const one: number = 1;"),
        (
            "/app/lib/index.ts",
            "export { one as alias } from '../util.js'; export const two = 2;",
        ),
    ]);
    let code = "import { one } from './util.js'; import { two, alias } from './lib'; one + two + alias";
    let (_, result) = host.feed(session("/app/main.ts"), code);
    assert_eq!(result.expect("feed"), MontyObject::int(4));
    // `./util.js` stands for `util.ts`; `./lib` tries each extension, then the directory's index
    assert_eq!(
        host.reads,
        [
            "/app/util.js",
            "/app/util.ts",
            "/app/lib.ts",
            "/app/lib.tsx",
            "/app/lib.js",
            "/app/lib.jsx",
            "/app/lib.mts",
            "/app/lib.mjs",
            "/app/lib/index.ts",
        ]
    );
}

#[test]
fn modules_load_once_and_stay_live_across_feeds() {
    let mut host = Host::new(&[(
        "/counter.js",
        "export let count = 0; export function bump() { count += 1; return count; }",
    )]);
    let (repl, result) = host.feed(session("main.js"), "import { count, bump } from './counter.js'; count");
    assert_eq!(result.expect("first feed"), MontyObject::int(0));
    let (repl, result) = host.feed(repl, "bump(); bump(); count");
    assert_eq!(result.expect("second feed"), MontyObject::int(2));
    let (_, result) = host.feed(repl, "import * as again from '/counter.js'; again.count");
    assert_eq!(result.expect("third feed"), MontyObject::int(2));
    assert_eq!(host.reads, ["/counter.js"]);
}

#[test]
fn failed_imports_report_like_node() {
    let mut host = Host::new(&[
        ("/fine.js", "export const value = 1;"),
        ("/broken.js", "export const value = 1;\nnull.boom;\n"),
    ]);
    let (_, result) = host.feed(session("main.js"), "import './missing.mjs';");
    let error = result.expect_err("a missing module");
    assert_eq!(
        error.summary(),
        "Error: Cannot find module '/missing.mjs' imported from main.js"
    );
    let (_, result) = host.feed(session("main.js"), "import 'left-pad';");
    let error = result.expect_err("a package");
    assert_eq!(
        error.summary(),
        "Error: Cannot find package 'left-pad' imported from main.js"
    );
    let (_, result) = host.feed(session("main.js"), "import { nope } from './fine.js';");
    let error = result.expect_err("a missing export");
    assert_eq!(
        error.summary(),
        "SyntaxError: The requested module './fine.js' does not provide an export named 'nope'"
    );
    // a throw in a module body names the module's file in the traceback
    let (_, result) = host.feed(session("main.js"), "import { value } from './broken.js';");
    let error = result.expect_err("a module that throws");
    let files: Vec<&str> = error.traceback().iter().map(|frame| frame.filename.as_str()).collect();
    assert_eq!(files, ["main.js", "/broken.js"]);
    assert_eq!(
        error.summary(),
        "TypeError: Cannot read properties of null (reading 'boom')"
    );
}

#[test]
fn a_suspended_import_survives_a_dump() {
    let mut host = Host::new(&[("/value.ts", "export default 40 as number;")]);
    let progress = session("main.js").feed(
        "const { default: value } = await import('./value.ts'); value + 2",
        &NamedValues::new(),
        PrintWriter::Disabled,
    );
    let JsProgress::Suspended(suspension) = progress else {
        panic!("expected the module read");
    };
    let bytes = dump(JsSessionRef::Suspended(&suspension)).expect("dump");
    drop(suspension);
    let Ok(JsDump::Suspended(mut loaded)) = JsDump::load(&bytes) else {
        panic!("expected a suspended dump");
    };
    let answer = host.answer(&mut loaded);
    let (_, result) = host.finish(loaded.resume_call(answer, PrintWriter::Disabled));
    assert_eq!(result.expect("feed"), MontyObject::int(42));
}
