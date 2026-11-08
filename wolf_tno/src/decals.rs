//! Two-pass stereo's decals (blood, bullet holes) in both eyes.
//!
//! A decal's fragment shader takes its pixel's window position and the scene depth under it back
//! into the world with four rows the engine gives it (`_fa_[2..5]`, the render parm
//! `decalPosToLocalBoxSpace`), and draws only where that point falls inside its box. The rows
//! belong to an eye, but each decal model holds one set, filled once a frame for the first eye
//! that draws it: the left eye's, in both passes. The eyes' frustums are not mirror images
//! (the headset's), so the right eye's pixels carried by the left eye's rows land far off the
//! box and every pixel is clipped: the decal is missing from the right eye.
//!
//! In the right eye's pass each decal program is given the right eye's rows instead,
//! `left · T · E⁻¹ · T⁻¹` ([`eye_matrix::right_unprojection`]), `E` the eye matrix worked out from
//! the eyes' own projections and distance ([`eye_matrix::from_projections`]); in any other pass
//! the engine's go back. Only rows the left eye's pass drew with are carried: a decal only the
//! right eye saw was given the right eye's rows by the engine itself.
//!
//! The decal programs are known by their uniforms alone (the game's render programs `decaladd`,
//! `decalblend`, `decalblood`, `decalfilter`, `decalreplace` and `decalenvadd`: no other program
//! has their set), asked once of each program the engine binds. The passes are counted by the
//! colour and depth clear that begins each, as single pass counts them. Single pass gives its own
//! decals the right eye's rows ([`crate::single_pass::draws`]): this is for two-pass stereo only.

use crate::single_pass::eye_matrix::{self, Rows};
use crate::single_pass::gl_api;
use monaka_core::sync::Locked;
use monaka_hook::module::Module;
use monaka_hook::{Hooks, InFlight, Original};
use monaka_producer::log;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
use std::time::{Duration, Instant};

/// The engine's projection of each eye as last made (by rows, GL convention), from the eye site's
/// frustum maker ([`projected`]).
static PROJECTIONS: Mutex<[Option<[f32; 16]>; 2]> = Mutex::new([None, None]);
/// Each eye's distance from the view centre the engine was last given (game units, f32 bits).
static SEPARATION: AtomicU32 = AtomicU32::new(0);

/// The eye site made eye `eye`'s projection `matrix` (two-pass stereo, the headset's frustum).
pub fn projected(eye: usize, matrix: [f32; 16]) {
    if let Some(slot) = PROJECTIONS.locked().get_mut(eye) {
        *slot = Some(matrix);
    }
}

/// The eye site gave the engine `separation` units from the view centre to each eye.
pub fn separated(separation: f32) {
    SEPARATION.store(separation.to_bits(), Relaxed);
}

/// The eye matrix of the eyes as last drawn: none before both projections are known.
fn eye_matrix() -> Option<Rows> {
    let [Some(left), Some(right)] = *PROJECTIONS.locked() else { return None };
    let separation = f32::from_bits(SEPARATION.load(Relaxed));
    (separation.is_finite() && separation > 0.0).then_some(())?;
    eye_matrix::from_projections(&left, &right, 2.0 * separation)
}

// ---- The decal programs ----

/// The uniforms (names, arrays without `[0]`) of a decal program, but for `_fa_`'s length (at
/// least [`ROWS_END`]): the other programs with these names have at most 4 rows.
const DECAL_UNIFORMS: [&[&str]; 2] = [
    &["_fa_", "_va_", "samp_transmap", "samp_viewdepthmap"],
    &["_fa_", "_va_", "samp_dynamicenvmap", "samp_sparebumpmap", "samp_sparebumpmap2", "samp_sparespecularmap", "samp_viewdepthmap"],
];
/// The unprojection's first row in `_fa_`, and the row after its last.
const ROWS_AT: usize = 2;
const ROWS_END: usize = ROWS_AT + 4;

/// A decal program: where its rows are, the engine's last given and whether the right eye's stand
/// in for them.
struct Decal {
    /// The location of `_fa_[2]` (the next three rows follow it).
    at: i32,
    engine: Rows,
    seen: [bool; 4],
    given: bool,
}

impl Decal {
    fn complete(&self) -> Option<&Rows> {
        self.seen.iter().all(|&s| s).then_some(&self.engine)
    }
}

#[derive(Default)]
struct State {
    /// Each program the engine bound: a decal, or none.
    programs: HashMap<u32, Option<Decal>>,
    current: u32,
    /// The pass (a colour and depth clear begins each): 1 the left eye's, 2 the right eye's.
    pass: u32,
    /// The rows the left eye's pass gave decals this frame.
    left: Vec<Rows>,
    /// The frame's eye matrix (from [`eye_matrix`], at the right eye's pass).
    matrix: Option<Rows>,
    counts: Counts,
    checked: bool,
}

#[derive(Default)]
struct Counts {
    frames: u64,
    /// Frames by how many passes they had: 0, 1, 2, more.
    passes: [u64; 4],
    decal_programs: u64,
    /// The right eye's decal rows made the right eye's, left as the engine's (not the left eye's
    /// rows, a decal only the right eye saw), and not made for want of an eye matrix.
    carried: u64,
    own: u64,
    no_matrix: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

type GetProgramIvFn = unsafe extern "system" fn(u32, u32, *mut i32);
type GetActiveUniformFn = unsafe extern "system" fn(u32, u32, i32, *mut i32, *mut i32, *mut u32, *mut u8);
type GetUniformLocationFn = unsafe extern "system" fn(u32, *const u8) -> i32;

/// What the GL calls the hooks make of their own.
struct Calls {
    program_uniform_4fv: ProgramUniform4fvFn,
    get_program_iv: GetProgramIvFn,
    get_active_uniform: GetActiveUniformFn,
    get_uniform_location: GetUniformLocationFn,
}

static CALLS: std::sync::OnceLock<Option<Calls>> = std::sync::OnceLock::new();

fn calls() -> Option<&'static Calls> {
    CALLS
        .get_or_init(|| {
            let get = |name: &str| gl_api::address(name);
            // SAFETY: each is the driver's function of that name, of the type its specification gives.
            unsafe {
                Some(Calls {
                    program_uniform_4fv: std::mem::transmute::<usize, ProgramUniform4fvFn>(get("glProgramUniform4fv")?),
                    get_program_iv: std::mem::transmute::<usize, GetProgramIvFn>(get("glGetProgramiv")?),
                    get_active_uniform: std::mem::transmute::<usize, GetActiveUniformFn>(get("glGetActiveUniform")?),
                    get_uniform_location: std::mem::transmute::<usize, GetUniformLocationFn>(get("glGetUniformLocation")?),
                })
            }
        })
        .as_ref()
}

const GL_ACTIVE_UNIFORMS: u32 = 0x8B86;

/// `program` as a decal program (its rows' location), or none: asked once of each program.
fn decal_of(calls: &Calls, program: u32) -> Option<Decal> {
    let mut count = 0;
    // SAFETY: a query of the engine's linked program into a local.
    unsafe { (calls.get_program_iv)(program, GL_ACTIVE_UNIFORMS, &mut count) };
    if !(1..=64).contains(&count) {
        return None;
    }
    let mut names = Vec::new();
    let mut rows = 0;
    for index in 0..count as u32 {
        let mut name = [0u8; 64];
        let (mut length, mut size, mut kind) = (0, 0, 0);
        // SAFETY: the uniform's name into a buffer of the length given.
        unsafe { (calls.get_active_uniform)(program, index, name.len() as i32, &mut length, &mut size, &mut kind, name.as_mut_ptr()) };
        let name = String::from_utf8_lossy(&name[..length.clamp(0, 64) as usize]).into_owned();
        let name = name.strip_suffix("[0]").unwrap_or(&name).to_owned();
        if name == "_fa_" {
            rows = size;
        }
        names.push(name);
    }
    names.sort();
    if rows < ROWS_END as i32 || !DECAL_UNIFORMS.iter().any(|set| set.len() == names.len() && set.iter().zip(&names).all(|(a, b)| a == b)) {
        return None;
    }
    let location = |row: usize| {
        let name = gl_api::c_name(&format!("_fa_[{row}]"));
        // SAFETY: a NUL-terminated name.
        unsafe { (calls.get_uniform_location)(program, name.as_ptr()) }
    };
    let at = location(ROWS_AT);
    // The rows are given as one run of four: their locations must follow on.
    (at >= 0 && (1..4).all(|k| location(ROWS_AT + k) == at + k as i32)).then_some(Decal { at, engine: [[0.0; 4]; 4], seen: [false; 4], given: false })
}

/// The rows into `program` (not necessarily the one in use).
fn give(calls: &Calls, program: u32, at: i32, rows: &Rows) {
    // SAFETY: four vec4 rows into the engine's program, at its own array's location.
    unsafe { (calls.program_uniform_4fv)(program, at, 4, rows.as_ptr().cast()) };
}

/// Whether `rows` are among the left eye's pass's this frame.
fn drawn_left(left: &[Rows], rows: &Rows) -> bool {
    left.iter().any(|l| l.iter().flatten().zip(rows.iter().flatten()).all(|(a, b)| a.to_bits() == b.to_bits()))
}

/// The right eye's rows for a decal whose engine rows are `engine`, when they are the left eye's.
fn right_rows(state: &mut State, engine: &Rows) -> Option<Rows> {
    if !drawn_left(&state.left, engine) {
        state.counts.own += 1;
        return None;
    }
    let Some(right) = state.matrix.as_ref().and_then(|e| eye_matrix::right_unprojection(e, engine)) else {
        state.counts.no_matrix += 1;
        return None;
    };
    state.counts.carried += 1;
    if !state.checked {
        state.checked = true;
        check(engine, &right);
    }
    Some(right)
}

/// Logs, once a run, where the right eye's rows look from against the left eye's: the eyes' own
/// distance apart, to the right.
fn check(left: &Rows, right: &Rows) {
    let separation = f32::from_bits(SEPARATION.load(Relaxed));
    let (Some(a), Some(b), Some(across)) = (eye_matrix::eye_of(left), eye_matrix::eye_of(right), eye_matrix::right_of(left)) else {
        log!("decals: the right eye's rows look from nowhere ({left:?} gave {right:?})");
        return;
    };
    let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let along: f64 = across.iter().zip(d).map(|(r, d)| r * d).sum();
    let distance = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    log!("decals: the right eye's rows look from {distance:.3} units from the left eye's, {along:.3} of it to the right (the eyes are {:.3} apart)", 2.0 * separation);
}

// ---- The passes ----

/// A pass begins: the right eye's rows given to the decal programs holding the left eye's, or the
/// engine's given back.
fn pass_begins(state: &mut State) {
    let Some(calls) = calls() else { return };
    state.pass += 1;
    if state.pass == 2 {
        state.matrix = eye_matrix();
    }
    let right_pass = state.pass == 2;
    let programs: Vec<u32> = state.programs.iter().filter(|(_, d)| d.is_some()).map(|(p, _)| *p).collect();
    for program in programs {
        let Some(Some(decal)) = state.programs.get(&program) else { continue };
        let (at, given, engine) = (decal.at, decal.given, decal.complete().copied());
        if right_pass && !given {
            // Only a program last given the left eye's rows (one the left eye drew with this frame).
            if let Some(engine) = engine.filter(|e| drawn_left(&state.left, e))
                && let Some(right) = right_rows(state, &engine)
            {
                give(calls, program, at, &right);
                if let Some(Some(decal)) = state.programs.get_mut(&program) {
                    decal.given = true;
                }
            }
        } else if !right_pass && given {
            if let Some(engine) = engine {
                give(calls, program, at, &engine);
            }
            if let Some(Some(decal)) = state.programs.get_mut(&program) {
                decal.given = false;
            }
        }
    }
}

/// Rows uploaded to `program` from `location` (`count` vec4s at `values`): kept as the engine's,
/// and in the right eye's pass made the right eye's on their way to the driver. The values to
/// send on (the engine's own, or a copy changed).
fn uploaded(program: u32, location: i32, count: i32, values: *const f32) -> Option<Vec<f32>> {
    if values.is_null() || count <= 0 {
        return None;
    }
    let mut guard = STATE.locked();
    let state = guard.as_mut()?;
    let pass = state.pass;
    let Some(Some(decal)) = state.programs.get_mut(&program) else { return None };
    let mut touched = false;
    for row in 0..4 {
        let offset = decal.at + row as i32 - location;
        if offset >= 0 && offset < count {
            // SAFETY: the engine's buffer holds `count` vec4s.
            decal.engine[row] = unsafe { *values.add(offset as usize * 4).cast::<[f32; 4]>() };
            decal.seen[row] = true;
            touched = true;
        }
    }
    if !touched {
        return None;
    }
    decal.given = false;
    let (at, engine) = (decal.at, decal.complete().copied()?);
    match pass {
        1 => {
            if !drawn_left(&state.left, &engine) && state.left.len() < 256 {
                state.left.push(engine);
            }
            None
        }
        2 => {
            let right = right_rows(state, &engine)?;
            if let Some(Some(decal)) = state.programs.get_mut(&program) {
                decal.given = true;
            }
            // SAFETY: the engine's buffer holds `count` vec4s.
            let mut out = unsafe { std::slice::from_raw_parts(values, count as usize * 4) }.to_vec();
            for (row, values) in right.iter().enumerate() {
                let offset = at + row as i32 - location;
                if offset >= 0 && offset < count {
                    out[offset as usize * 4..offset as usize * 4 + 4].copy_from_slice(values);
                } else {
                    // A row outside this upload: given on its own.
                    let Some(calls) = calls() else { continue };
                    // SAFETY: one vec4 into the engine's program, at its row's location.
                    unsafe { (calls.program_uniform_4fv)(program, at + row as i32, 1, values.as_ptr()) };
                }
            }
            Some(out)
        }
        _ => None,
    }
}

// ---- The hooks ----

type UseProgramFn = unsafe extern "system" fn(u32);
type Uniform4fvFn = unsafe extern "system" fn(i32, i32, *const f32);
type ProgramUniform4fvFn = unsafe extern "system" fn(u32, i32, i32, *const f32);
type ClearFn = unsafe extern "system" fn(u32);
type DeleteProgramFn = unsafe extern "system" fn(u32);

static USE_PROGRAM: Original<UseProgramFn> = Original::new();
static UNIFORM_4FV: Original<Uniform4fvFn> = Original::new();
static PROGRAM_UNIFORM_4FV: Original<ProgramUniform4fvFn> = Original::new();
static CLEAR: Original<ClearFn> = Original::new();
static DELETE_PROGRAM: Original<DeleteProgramFn> = Original::new();

static HOOKS: Mutex<Option<Hooks>> = Mutex::new(None);
/// The render thread has given the engine's rows back and the hooks may come out.
static LET_GO: AtomicBool = AtomicBool::new(true);
static INSTALL_TRIED: AtomicBool = AtomicBool::new(false);

const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_DEPTH_BUFFER_BIT: u32 = 0x0100;

unsafe extern "system" fn use_program(program: u32) {
    let flight = InFlight::enter();
    if let Some(state) = STATE.locked().as_mut() {
        state.current = program;
        if program != 0
            && !state.programs.contains_key(&program)
            && let Some(calls) = calls()
        {
            let decal = decal_of(calls, program);
            if decal.is_some() {
                state.counts.decal_programs += 1;
            }
            state.programs.insert(program, decal);
        }
    }
    // SAFETY: forwards the game's own call.
    unsafe { USE_PROGRAM.get(&flight)(program) }
}

unsafe extern "system" fn uniform_4fv(location: i32, count: i32, values: *const f32) {
    let flight = InFlight::enter();
    let current = STATE.locked().as_ref().map_or(0, |s| s.current);
    let changed = uploaded(current, location, count, values);
    let values = changed.as_ref().map_or(values, |v| v.as_ptr());
    // SAFETY: forwards the game's own call (with the right eye's rows where they stand in).
    unsafe { UNIFORM_4FV.get(&flight)(location, count, values) }
}

unsafe extern "system" fn program_uniform_4fv(program: u32, location: i32, count: i32, values: *const f32) {
    let flight = InFlight::enter();
    let changed = uploaded(program, location, count, values);
    let values = changed.as_ref().map_or(values, |v| v.as_ptr());
    // SAFETY: forwards the game's own call (with the right eye's rows where they stand in).
    unsafe { PROGRAM_UNIFORM_4FV.get(&flight)(program, location, count, values) }
}

unsafe extern "system" fn clear(mask: u32) {
    let flight = InFlight::enter();
    if mask & (GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT) == GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT
        && let Some(state) = STATE.locked().as_mut()
    {
        pass_begins(state);
    }
    // SAFETY: forwards the game's own call.
    unsafe { CLEAR.get(&flight)(mask) }
}

unsafe extern "system" fn delete_program(program: u32) {
    let flight = InFlight::enter();
    if let Some(state) = STATE.locked().as_mut() {
        state.programs.remove(&program);
    }
    // SAFETY: forwards the game's own call.
    unsafe { DELETE_PROGRAM.get(&flight)(program) }
}

/// The hooks in (render thread, the context current): whether they went in.
fn install() -> bool {
    let Some(exe) = Module::find(&monaka_hook::module::host_name()) else {
        log!("decals: off: the executable is not found");
        return false;
    };
    if calls().is_none() {
        log!("decals: off: the driver lacks a GL function used");
        return false;
    }
    let opengl = Module::find("opengl32.dll");
    let mut hooks = Hooks::default();
    let mut found = Vec::new();
    macro_rules! hook {
        ($original:expr, $name:literal, $detour:expr, $required:expr) => {{
            let mut at: Vec<usize> = [gl_api::address($name), opengl.as_ref().and_then(|m| m.export($name))]
                .into_iter()
                .flatten()
                .flat_map(|address| crate::single_pass::draws::slots(&exe, address))
                .collect();
            at.sort_unstable();
            at.dedup();
            found.push(format!("{} {}", $name, at.len()));
            if at.is_empty() && $required {
                log!("decals: off: the engine's {} is not in its data ({})", $name, found.join(", "));
                return false;
            }
            for slot in &at {
                // SAFETY: the slot holds the GL function of that name, called through it.
                if let Err(e) = unsafe { hooks.pointer(&$original, $name, *slot, $detour) } {
                    log!("decals: off: {e}");
                    return false;
                }
            }
        }};
    }
    hook!(USE_PROGRAM, "glUseProgram", use_program as UseProgramFn, true);
    hook!(UNIFORM_4FV, "glUniform4fv", uniform_4fv as Uniform4fvFn, true);
    hook!(PROGRAM_UNIFORM_4FV, "glProgramUniform4fv", program_uniform_4fv as ProgramUniform4fvFn, false);
    hook!(CLEAR, "glClear", clear as ClearFn, true);
    hook!(DELETE_PROGRAM, "glDeleteProgram", delete_program as DeleteProgramFn, false);
    log!("decals: the engine's GL functions found: {}", found.join(", "));
    if let Err(e) = hooks.enable() {
        let _ = hooks.disable();
        log!("decals: off: {e}");
        return false;
    }
    LET_GO.store(false, Release);
    *HOOKS.locked() = Some(hooks);
    true
}

/// At each `SwapBuffers` (render thread): the hooks in once views are built, while `on`; the
/// frame's passes ended (the engine's rows given back); at the stop, the engine's rows back in
/// every decal program before the hooks come out.
pub fn frame(on: bool) {
    if !on {
        if HOOKS.locked().is_some() && !LET_GO.load(Acquire) {
            stop();
        }
        return;
    }
    if HOOKS.locked().is_none() {
        if INSTALL_TRIED.load(Relaxed) || crate::providers::eye_site::builds() == 0 {
            return;
        }
        INSTALL_TRIED.store(true, Relaxed);
        *STATE.locked() = Some(State::default());
        if !install() {
            *STATE.locked() = None;
        }
        return;
    }
    let mut guard = STATE.locked();
    let Some(state) = guard.as_mut() else { return };
    let passes = state.pass as usize;
    state.counts.passes[passes.min(3)] += 1;
    state.counts.frames += 1;
    // The frame's last pass is over: the next frame's first begins with the engine's rows.
    state.pass = 0;
    if let Some(calls) = calls() {
        for (&program, decal) in state.programs.iter_mut() {
            if let Some(decal) = decal.as_mut().filter(|d| d.given) {
                if let Some(engine) = decal.complete() {
                    give(calls, program, decal.at, engine);
                }
                decal.given = false;
            }
        }
    }
    state.left.clear();
    if state.counts.frames == 600 || state.counts.frames.is_multiple_of(36_000) {
        log!("{}", describe(state));
    }
}

/// The engine's rows back in every decal program (render thread), and the hooks free to come out.
fn stop() {
    if let Some(state) = STATE.locked().as_mut()
        && let Some(calls) = calls()
    {
        for (&program, decal) in state.programs.iter_mut() {
            if let Some(decal) = decal.as_mut().filter(|d| d.given) {
                if let Some(engine) = decal.complete() {
                    give(calls, program, decal.at, engine);
                }
                decal.given = false;
            }
        }
        state.pass = 0;
        state.left.clear();
    }
    LET_GO.store(true, Release);
}

/// At the stop (another thread): waits a little for the render thread to give the rows back.
pub fn give_back() {
    let until = Instant::now() + Duration::from_millis(500);
    while !LET_GO.load(Acquire) && HOOKS.locked().is_some() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether the engine's rows are back, the hooks out.
pub fn let_go() -> Result<(), monaka_producer::Rejection> {
    let mut hooks = HOOKS.locked();
    if hooks.is_some() && !LET_GO.load(Acquire) {
        return Err(monaka_producer::Rejection::not_ready("decals: the render thread has not given the engine's rows back yet"));
    }
    if let Some(mut hooks) = hooks.take()
        && let Err(e) = hooks.disable()
    {
        log!("decals: {e}");
    }
    InFlight::wait_idle(500);
    INSTALL_TRIED.store(false, Relaxed);
    *STATE.locked() = None;
    Ok(())
}

fn describe(state: &State) -> String {
    let c = &state.counts;
    format!(
        "decals: {} decal programs of {} seen; {} frames ({} with two passes, {} with one, {} with none, {} with more); right eye's rows given {} times, the engine's kept {} times (a decal only the right eye saw), {} without an eye matrix",
        c.decal_programs,
        state.programs.len(),
        c.frames,
        c.passes[2],
        c.passes[1],
        c.passes[0],
        c.passes[3],
        c.carried,
        c.own,
        c.no_matrix
    )
}

pub fn summary() -> String {
    STATE.locked().as_ref().map(describe).unwrap_or_default()
}

#[cfg(test)]
mod tests;
