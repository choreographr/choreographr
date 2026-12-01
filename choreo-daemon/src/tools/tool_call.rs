//! The bridge between the two `define_tool!` forms and the one generated
//! `impl Tool`.
//!
//! The macro emits a single `impl Tool` body, so nothing about the trait
//! implementation is written per form. The forms differ in exactly one thing: an
//! exec fn declared with the `ctx` marker is *given* the call's [`ToolContext`],
//! and a plain one is not. Each form passes its exec fn as a value — a fn item
//! coerces to the `fn` pointer the bridge declares — to one of the two functions
//! here, and the bridge makes that one decision: [`with_ctx`] forwards the
//! context, [`without_ctx`] drops it.
//!
//! This lives in its own module, rather than beside the macro, because the
//! macro's expansion names the bridge by path: a `macro_rules!` arm cannot define
//! both functions once per expansion, so they must be ordinary items outside the
//! macro body. Keeping them here also gives the forwarding contract — the one
//! thing the two forms do differently — a single documented home, instead of
//! burying it in the parent module's several thousand lines.
//!
//! Two properties are worth knowing when reading a tool's generated `execute`:
//!
//! - The forwarding is plain Rust, so it is exercised by unit tests without
//!   expanding a macro.
//! - The exec fn's own arity makes the choice type-checked: a plain exec fn
//!   cannot be handed a context, and a ctx exec fn cannot be called without one,
//!   so a form wired to the wrong bridge does not compile.

use std::path::Path;

use super::context::ToolContext;

/// The exec-fn shape the `ctx` form declares: arguments, working directory, and
/// the call's context.
pub(crate) type CtxExecFn<A, E> = fn(&A, Option<&Path>, Option<&ToolContext>) -> Result<String, E>;

/// The exec-fn shape the plain form declares: arguments and working directory.
pub(crate) type PlainExecFn<A, E> = fn(&A, Option<&Path>) -> Result<String, E>;

/// Call an exec fn that declares the `ctx` form's signature, forwarding the
/// call's context.
///
/// Every argument is passed through untouched: `args` and `working_dir` are what
/// both forms forward, and `ctx` is exactly what the generated `execute` was
/// handed — including `None`, so a tool invoked outside a dispatched call sees no
/// context rather than a synthesized one.
// `with_ctx`'s only in-crate caller is the ctx arm of `define_tool!` — a macro
// arm the dead-code pass cannot see, because no tool has opted into the ctx form
// yet (the macro's unit-test probe is its one expansion). A tool that adopts the
// ctx form makes this expectation unfulfilled, which is the cue to delete it.
#[cfg_attr(not(test), expect(dead_code))]
pub(crate) fn with_ctx<A, E>(
    args: &A,
    working_dir: Option<&Path>,
    ctx: Option<&ToolContext>,
    exec: CtxExecFn<A, E>,
) -> Result<String, E> {
    exec(args, working_dir, ctx)
}

/// Call an exec fn that declares the plain form's signature, discarding the
/// call's context.
///
/// `ctx` is accepted only so the generated `execute` can call either bridge with
/// one argument list; a plain tool never asked for a context, so it must not be
/// able to start depending on one. The exec fn's signature — no context
/// parameter — is what enforces that: this bridge has nowhere to pass one even
/// if it wanted to.
pub(crate) fn without_ctx<A, E>(
    args: &A,
    working_dir: Option<&Path>,
    _ctx: Option<&ToolContext>,
    exec: PlainExecFn<A, E>,
) -> Result<String, E> {
    exec(args, working_dir)
}
