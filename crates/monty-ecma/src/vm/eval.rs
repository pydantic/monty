//! Indirect `eval` and the `Function` constructors: source compiled into the
//! session at run time and run at global scope. A direct `eval(s)` call is
//! an ordinary global call, so it cannot see the caller's locals.

use std::sync::Arc;

use oxc_allocator::Allocator;
use oxc_span::GetSpan;

use super::{Vm, call::Invocation};
use crate::{
    compile::{CompileTarget, compile},
    dialect::Dialect,
    error::{CompileError, RunResult, Throw},
    function::{Function, FunctionKind},
    parse::parse,
    realm::ErrorKind,
    resolve::Analysis,
    value::JsValue,
};

/// The script name compiled source reports in tracebacks.
const EVAL_NAME: &str = "<anonymous>";

/// Which function a `Function`-family constructor builds.
#[derive(Clone, Copy)]
pub(crate) enum FunctionSource {
    Normal,
    Async,
    Generator,
}

impl Vm<'_> {
    /// `eval(source)` at global scope: the completion value of `source`.
    pub(crate) fn eval_script(&mut self, source: &str) -> RunResult<JsValue> {
        let function = self.compile_eval(source, false)?;
        let global = self.session.realm.global;
        self.session.heap.inc_ref(global);
        self.enter_nested(|vm| {
            let depth = vm.frames.len();
            vm.push_frame(function, None, Vec::new(), Invocation::call(JsValue::Ref(global)))?;
            vm.run_to_return(depth)
        })
    }

    /// `new Function(...params, body)` and its async and generator forms.
    pub(crate) fn function_from_source(
        &mut self,
        kind: FunctionSource,
        params: &str,
        body: &str,
    ) -> RunResult<JsValue> {
        let keyword = match kind {
            FunctionSource::Normal => "function",
            FunctionSource::Async => "async function",
            FunctionSource::Generator => "function*",
        };
        let source = format!("({keyword} anonymous({params}\n) {{\n{body}\n}})");
        let function = self.compile_eval(&source, true)?;
        self.enter_nested(|vm| {
            let depth = vm.frames.len();
            vm.push_frame(function, None, Vec::new(), Invocation::call(JsValue::Undefined))?;
            vm.run_to_return(depth)
        })
    }

    /// Parses and compiles `source` as an `Eval` body and publishes its
    /// functions; `single` requires one statement (a `Function` source).
    fn compile_eval(&mut self, source: &str, single: bool) -> RunResult<Arc<Function>> {
        if source.len() > u32::MAX as usize / 2 {
            return Err(self.throw_error(ErrorKind::RangeError, "Invalid string length"));
        }
        let Ok(feed) = u32::try_from(self.session.interns.add_source(source, EVAL_NAME)) else {
            return Err(self.throw_error(ErrorKind::RangeError, "Too many compiled sources"));
        };
        let allocator = Allocator::default();
        let parsed = parse(&allocator, source, Dialect::from_script_name("eval.js"), EVAL_NAME);
        self.tracker().check_memory_time()?;
        let compiled = parsed.and_then(|(program, scoping)| {
            if let Some(statement) = program.body.iter().find(|s| s.is_module_declaration()) {
                let span = statement.span();
                return Err(CompileError::syntax(
                    "Cannot use import statement outside a module",
                    (span.start, span.end),
                ));
            }
            if single && program.body.len() != 1 {
                return Err(CompileError::syntax("Arg string terminates parameters early", (0, 0)));
            }
            let analysis = Analysis::new(&program, scoping);
            let session = &mut self.session;
            compile(
                &program,
                &analysis,
                feed,
                CompileTarget::Eval,
                &mut session.interns,
                &mut session.script,
            )
        });
        self.tracker().check_memory_time()?;
        let compiled = match compiled {
            Ok(compiled) => compiled,
            Err(err) => {
                let exc = err.into_exception(EVAL_NAME, source);
                return Err(Throw::Value(self.exception_value(&exc)));
            }
        };
        // eval code is sloppy unless it opts in; a substring test may treat a
        // sloppy source as strict, which only keeps `this` undefined
        let sloppy = !source.contains("use strict");
        for mut function in compiled.functions {
            function.sloppy_this = sloppy
                && matches!(
                    function.kind,
                    FunctionKind::Normal
                        | FunctionKind::Async {
                            arrow: false,
                            method: false
                        }
                        | FunctionKind::Generator { method: false }
                );
            self.session.interns.add_function(function);
        }
        let id = self.session.interns.add_function(compiled.module);
        Ok(Arc::clone(self.session.interns.function(id)))
    }
}
