//! Synthetic borderless fullscreen / docked-bar z-order reproducer.
//!
//! Usage:
//!   cargo run -p zebar --example repro_fullscreen_bar_zorder -- --live
//!   cargo run -p zebar --example repro_fullscreen_bar_zorder --
//!     --self-contained --mode verify-baseline-fail
//!   cargo run -p zebar --example repro_fullscreen_bar_zorder -- --live
//!     --mode verify-pass --hold-seconds 15
//!
//! Modes (`--mode`):
//! - `verify-pass` (default for `--live`): fail closed unless fixed Bug 1
//!   behavior holds across repeated focus cycles for both a normal-band
//!   and a `WS_EX_TOPMOST` borderless fullscreen window.
//! - `verify-baseline-fail`: exit 0 only when the unpatched Bug 1 failure
//!   is witnessed (unfocused fullscreen still covers the bar). With a real
//!   foreground window, focus must actually be the peer on that step.
//!   `barAboveGame` unexpectedly true fails. A missing foreground also
//!   fails, unless `--allow-no-foreground` is set.
//!
//! `--allow-no-foreground` skips the failure when `GetForegroundWindow`
//! is null after `SetForegroundWindow` (non-interactive smoke). Z-order
//! checks still run. `verify-baseline-fail` then accepts the z-order
//! symptom as the witness. A non-null foreground that did not transition
//! to the game and then the peer still fails.
//!
//! Bug 2 / Bug 3 checks can be added as further runners beside `run_bug1`
//! without changing argument parsing or window setup.

#[cfg(not(target_os = "windows"))]
fn main() {
  eprintln!("repro_fullscreen_bar_zorder is Windows-only.");
  std::process::exit(1);
}

#[cfg(target_os = "windows")]
fn main() {
  std::process::exit(win_repro::run());
}

#[cfg(target_os = "windows")]
mod win_repro {
  use std::{
    env,
    ffi::c_void,
    mem::size_of,
    thread,
    time::{Duration, Instant},
  };

  use windows::{
    core::PCWSTR,
    Win32::{
      Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM},
      Graphics::{
        Dwm::{
          DwmGetWindowAttribute, DWMWA_CLOAKED,
          DWMWA_EXTENDED_FRAME_BOUNDS,
        },
        Gdi::{
          GetMonitorInfoW, MonitorFromWindow, MONITORINFO,
          MONITOR_DEFAULTTONEAREST,
        },
      },
      UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClassNameW, GetForegroundWindow, GetTopWindow, GetWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowTextW, IsIconic,
        IsWindowVisible, PeekMessageW, RegisterClassW,
        SetForegroundWindow, SetWindowPos, TranslateMessage,
        UnregisterClassW, GWL_EXSTYLE, GW_HWNDNEXT, HWND_TOP,
        HWND_TOPMOST, MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
      },
    },
  };

  const FOCUS_SETTLE_MS: u64 = 400;
  const BUG1_CYCLES: u32 = 2;

  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  enum ReproMode {
    VerifyPass,
    VerifyBaselineFail,
  }

  impl ReproMode {
    fn parse(raw: &str) -> Result<Self, String> {
      match raw {
        "verify-pass" => Ok(Self::VerifyPass),
        "verify-baseline-fail" => Ok(Self::VerifyBaselineFail),
        other => Err(format!(
          "unknown --mode {other} (expected verify-pass or verify-baseline-fail)"
        )),
      }
    }
  }

  struct ReproOptions {
    self_contained: bool,
    allow_no_foreground: bool,
    hold_seconds: u64,
    bar_hwnd: Option<HWND>,
    mode: ReproMode,
  }

  impl ReproOptions {
    fn parse(
      args: impl IntoIterator<Item = String>,
    ) -> Result<Self, String> {
      let args: Vec<String> = args.into_iter().collect();
      let mut self_contained = false;
      let mut allow_no_foreground = false;
      let mut hold_seconds = 0u64;
      let mut bar_hwnd = None;
      let mut mode = None;
      let mut i = 0;
      while i < args.len() {
        match args[i].as_str() {
          "--self-contained" => self_contained = true,
          "--live" => {}
          "--allow-no-foreground" => allow_no_foreground = true,
          "--hold-seconds" => {
            i += 1;
            let value =
              args.get(i).ok_or("--hold-seconds needs a value")?;
            hold_seconds = value
              .parse()
              .map_err(|_| format!("invalid --hold-seconds {value}"))?;
          }
          "--bar-hwnd" => {
            i += 1;
            let value = args.get(i).ok_or("--bar-hwnd needs a value")?;
            let raw =
              value.trim_start_matches("0x").trim_start_matches("0X");
            let parsed = usize::from_str_radix(raw, 16)
              .map_err(|_| format!("invalid --bar-hwnd {value}"))?;
            bar_hwnd = Some(HWND(parsed as *mut c_void));
          }
          "--mode" => {
            i += 1;
            let value = args.get(i).ok_or("--mode needs a value")?;
            mode = Some(ReproMode::parse(value)?);
          }
          other => return Err(format!("unknown argument {other}")),
        }
        i += 1;
      }

      Ok(Self {
        self_contained,
        allow_no_foreground,
        hold_seconds,
        bar_hwnd,
        // `--live` is the default invocation; `verify-pass` is its mode.
        mode: mode.unwrap_or(ReproMode::VerifyPass),
      })
    }
  }

  enum Bug1Step {
    GameFocused,
    GameUnfocused,
  }

  struct SynthWindow {
    hwnd: HWND,
    class_name: Vec<u16>,
    label: String,
  }

  unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
  ) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
  }

  impl SynthWindow {
    fn create(
      label: &str,
      rect: RECT,
      style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
      ex_style: windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE,
    ) -> Self {
      let class = format!("ZebarRepro-{label}-{}", uuid::Uuid::new_v4());
      let class_name: Vec<u16> =
        class.encode_utf16().chain(Some(0)).collect();
      let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
      };
      let atom = unsafe { RegisterClassW(&wc) };
      assert_ne!(atom, 0, "RegisterClassW failed for {label}");

      let title_str = format!("ZebarRepro {label}");
      let title: Vec<u16> =
        title_str.encode_utf16().chain(Some(0)).collect();
      let hwnd = unsafe {
        CreateWindowExW(
          ex_style,
          PCWSTR(class_name.as_ptr()),
          PCWSTR(title.as_ptr()),
          style,
          rect.left,
          rect.top,
          rect.right - rect.left,
          rect.bottom - rect.top,
          None,
          None,
          None,
          None,
        )
      }
      .expect("CreateWindowExW failed");

      Self {
        hwnd,
        class_name,
        label: label.to_string(),
      }
    }
  }

  impl Drop for SynthWindow {
    fn drop(&mut self) {
      unsafe {
        let _ = DestroyWindow(self.hwnd);
        let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), None);
      }
    }
  }

  fn pump_ms(ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
      let mut msg = MSG::default();
      unsafe {
        while PeekMessageW(
          &mut msg,
          HWND(std::ptr::null_mut()),
          0,
          0,
          PM_REMOVE,
        )
        .as_bool()
        {
          let _ = TranslateMessage(&msg);
          DispatchMessageW(&msg);
        }
      }
      thread::sleep(Duration::from_millis(10));
    }
  }

  fn rank_of(target: HWND) -> Option<usize> {
    let mut cur = unsafe { GetTopWindow(None) }.ok()?;
    let mut rank = 0usize;
    while !cur.0.is_null() {
      if cur == target {
        return Some(rank);
      }
      cur = unsafe { GetWindow(cur, GW_HWNDNEXT) }.ok()?;
      rank += 1;
    }
    None
  }

  fn is_topmost(hwnd: HWND) -> bool {
    (unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) }
      & WS_EX_TOPMOST.0 as isize)
      != 0
  }

  fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
      String::new()
    } else {
      String::from_utf16_lossy(&buf[..len as usize])
    }
  }

  fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
      String::new()
    } else {
      String::from_utf16_lossy(&buf[..len as usize])
    }
  }

  /// Same rect source as production `visible_window_rect`: extended frame
  /// bounds, then `GetWindowRect` when DWM has no non-empty rect.
  fn visible_window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    let dwm_ok = unsafe {
      DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        (&mut rect as *mut RECT).cast::<c_void>(),
        size_of::<RECT>() as u32,
      )
    };
    if dwm_ok.is_ok() && rect.right > rect.left && rect.bottom > rect.top {
      return Some(rect);
    }

    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_ok()
      && win_rect.right > win_rect.left
      && win_rect.bottom > win_rect.top
    {
      return Some(win_rect);
    }
    None
  }

  fn monitor_rect_of(hwnd: HWND) -> Option<RECT> {
    let hmon =
      unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmon.0.is_null() {
      return None;
    }
    let mut mi = MONITORINFO {
      cbSize: size_of::<MONITORINFO>() as u32,
      ..Default::default()
    };
    let ok: BOOL = unsafe { GetMonitorInfoW(hmon, &mut mi) };
    if ok.as_bool() {
      Some(mi.rcMonitor)
    } else {
      None
    }
  }

  /// Docked AppBar shape: a thin strip that touches a monitor edge and
  /// runs along most of that edge. Floating `Zebar - ` widgets are skipped
  /// so a live repro does not attach to them. Explicit `--bar-hwnd` is
  /// applied by the caller before this search.
  fn is_docked_edge_strip(hwnd: HWND) -> bool {
    let Some(rect) = visible_window_rect(hwnd) else {
      return false;
    };
    let Some(mon) = monitor_rect_of(hwnd) else {
      return false;
    };
    const EDGE_TOL: i32 = 2;
    const THIN_MAX: i32 = 200;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let mon_w = mon.right - mon.left;
    let mon_h = mon.bottom - mon.top;
    if width <= 0 || height <= 0 || mon_w <= 0 || mon_h <= 0 {
      return false;
    }
    let touches_top = rect.top <= mon.top + EDGE_TOL;
    let touches_bottom = rect.bottom >= mon.bottom - EDGE_TOL;
    let touches_left = rect.left <= mon.left + EDGE_TOL;
    let touches_right = rect.right >= mon.right - EDGE_TOL;
    let spans_width = width * 2 >= mon_w;
    let spans_height = height * 2 >= mon_h;
    let thin_height = height <= THIN_MAX && height * 2 < mon_h;
    let thin_width = width <= THIN_MAX && width * 2 < mon_w;
    ((touches_top || touches_bottom) && thin_height && spans_width)
      || ((touches_left || touches_right) && thin_width && spans_height)
  }

  fn find_live_zebar_bar() -> Option<HWND> {
    let mut cur = unsafe { GetTopWindow(None) }.ok()?;
    let mut fallback = None;
    while !cur.0.is_null() {
      if unsafe { IsWindowVisible(cur) }.as_bool() {
        let title = window_text(cur);
        if title.starts_with("Zebar - ") {
          if is_docked_edge_strip(cur) {
            return Some(cur);
          }
          if fallback.is_none() {
            fallback = Some(cur);
          }
        }
      }
      cur = match unsafe { GetWindow(cur, GW_HWNDNEXT) } {
        Ok(next) => next,
        Err(_) => break,
      };
    }
    fallback
  }

  fn monitor_info(hwnd: HWND) -> MONITORINFO {
    let hmon =
      unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
      cbSize: size_of::<MONITORINFO>() as u32,
      ..Default::default()
    };
    let ok: BOOL = unsafe { GetMonitorInfoW(hmon, &mut mi) };
    assert!(ok.as_bool(), "GetMonitorInfoW failed");
    mi
  }

  fn hwnd_hex(hwnd: HWND) -> String {
    format!("0x{:X}", hwnd.0 as usize)
  }

  fn note(failures: &mut Vec<String>, message: String) {
    eprintln!("FAIL: {message}");
    failures.push(message);
  }

  struct StepView {
    fg: HWND,
    bar_above_game: bool,
    unrel_above_game: bool,
    unrel_above_bar: bool,
    unrel_topmost: bool,
    ranks_known: bool,
  }

  fn observe(bar: HWND, game: HWND, unrel: HWND) -> StepView {
    let fg = unsafe { GetForegroundWindow() };
    let rb = rank_of(bar);
    let rg = rank_of(game);
    let ru = rank_of(unrel);
    let above = |a: Option<usize>, b: Option<usize>| match (a, b) {
      (Some(a), Some(b)) => Some(a < b),
      _ => None,
    };
    let bar_above_game = above(rb, rg);
    let unrel_above_game = above(ru, rg);
    let unrel_above_bar = above(ru, rb);
    StepView {
      fg,
      bar_above_game: bar_above_game.unwrap_or(false),
      unrel_above_game: unrel_above_game.unwrap_or(false),
      unrel_above_bar: unrel_above_bar.unwrap_or(false),
      unrel_topmost: is_topmost(unrel),
      ranks_known: bar_above_game.is_some()
        && unrel_above_game.is_some()
        && unrel_above_bar.is_some(),
    }
  }

  fn report(
    step: &str,
    bar: HWND,
    game: &SynthWindow,
    peer: &SynthWindow,
    unrel: &SynthWindow,
  ) {
    let view = observe(bar, game.hwnd, unrel.hwnd);
    println!(
      "{step:<44} | fg={} | bar(top={}) {}(top={}) {}(top={}) unrel(top={}) | barAboveGame={} unrelAboveGame={}",
      hwnd_hex(view.fg),
      u8::from(is_topmost(bar)),
      game.label,
      u8::from(is_topmost(game.hwnd)),
      peer.label,
      u8::from(is_topmost(peer.hwnd)),
      u8::from(view.unrel_topmost),
      u8::from(view.bar_above_game),
      u8::from(view.unrel_above_game),
    );
  }

  /// Returns whether this unfocused step witnessed the baseline Bug 1
  /// failure. A real peer foreground is required unless
  /// `--allow-no-foreground` waived a null foreground window.
  fn check_bug1_step(
    options: &ReproOptions,
    step: Bug1Step,
    label: &str,
    bar: HWND,
    expected_fg: HWND,
    game: HWND,
    unrel: HWND,
    failures: &mut Vec<String>,
  ) -> bool {
    let view = observe(bar, game, unrel);
    if view.fg == bar {
      note(failures, format!("{label}: bar stole focus"));
    }

    let fg_missing = view.fg.0.is_null();
    let foreground_ok = if fg_missing {
      if options.allow_no_foreground {
        println!(
          "{label}: foreground absent (--allow-no-foreground); still checking z-order"
        );
        true
      } else {
        let detail = match options.mode {
          ReproMode::VerifyBaselineFail => "foreground missing",
          ReproMode::VerifyPass => "GetForegroundWindow() is 0",
        };
        note(failures, format!("{label}: {detail}"));
        false
      }
    } else if view.fg != expected_fg {
      note(
        failures,
        format!(
          "{label}: foreground is {}, expected {}",
          hwnd_hex(view.fg),
          hwnd_hex(expected_fg)
        ),
      );
      false
    } else {
      true
    };

    if !view.unrel_topmost {
      note(failures, format!("{label}: unrel lost WS_EX_TOPMOST"));
    }
    if !view.ranks_known {
      note(
        failures,
        format!(
          "{label}: missing native z-order rank for bar, game, or unrel"
        ),
      );
      return false;
    }
    if view.unrel_above_game && !view.unrel_above_bar {
      note(
        failures,
        format!("{label}: unrel is above game but fell behind bar"),
      );
    }

    match (options.mode, step) {
      (ReproMode::VerifyPass, Bug1Step::GameFocused) => {
        if view.bar_above_game {
          note(
            failures,
            format!("{label}: focused game does not cover bar"),
          );
        }
      }
      (ReproMode::VerifyPass, Bug1Step::GameUnfocused) => {
        if !view.bar_above_game {
          note(
            failures,
            format!("{label}: unfocused game still covers bar"),
          );
        }
      }
      (ReproMode::VerifyBaselineFail, Bug1Step::GameFocused) => {
        if view.bar_above_game {
          note(
            failures,
            format!(
              "{label}: baseline invalid; bar is above the focused game"
            ),
          );
        }
      }
      (ReproMode::VerifyBaselineFail, Bug1Step::GameUnfocused) => {
        if view.bar_above_game {
          note(
            failures,
            format!(
              "{label}: barAboveGame unexpectedly true on unfocused fullscreen"
            ),
          );
        } else if foreground_ok {
          if fg_missing {
            println!(
              "{label}: baseline z-order witnessed without foreground (--allow-no-foreground)"
            );
          }
          return true;
        }
      }
    }
    false
  }

  struct FullscreenHit {
    hwnd: HWND,
    class_name: String,
  }

  fn is_shell_or_desktop_class(class_name: &str) -> bool {
    matches!(
      class_name,
      "Progman"
        | "WorkerW"
        | "Shell_TrayWnd"
        | "Shell_SecondaryTrayWnd"
        | "NotifyIconOverflowWindow"
        | "EdgeUiInputTopWndClass"
        | "DummyDwmListenerWindow"
        | "MultitaskingViewFrame"
        | "TaskSwitcherWnd"
    )
  }

  fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let ok = unsafe {
      DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        (&mut cloaked as *mut u32).cast::<c_void>(),
        size_of::<u32>() as u32,
      )
    };
    ok.is_ok() && cloaked != 0
  }

  fn rects_overlap(a: RECT, b: RECT) -> bool {
    a.left < b.right
      && a.right > b.left
      && a.top < b.bottom
      && a.bottom > b.top
  }

  fn rect_covers_monitor(window: RECT, monitor: RECT) -> bool {
    const TOL: i32 = 2;
    window.left <= monitor.left + TOL
      && window.top <= monitor.top + TOL
      && window.right >= monitor.right - TOL
      && window.bottom >= monitor.bottom - TOL
      && window.right > window.left
      && window.bottom > window.top
  }

  fn is_above(upper: HWND, lower: HWND) -> bool {
    match (rank_of(upper), rank_of(lower)) {
      (Some(upper), Some(lower)) => upper < lower,
      _ => false,
    }
  }

  /// Other visible, uncloaked, non-desktop windows that cover `monitor`
  /// and overlap the bar. Progman is full-monitor on this machine and
  /// must not count.
  fn other_fullscreen_windows(
    bar: HWND,
    monitor: RECT,
  ) -> Vec<FullscreenHit> {
    let Some(bar_rect) = visible_window_rect(bar) else {
      return Vec::new();
    };
    let mut hits = Vec::new();
    let mut cur = match unsafe { GetTopWindow(None) } {
      Ok(hwnd) => hwnd,
      Err(_) => return hits,
    };
    while !cur.0.is_null() {
      let visible = unsafe { IsWindowVisible(cur) }.as_bool();
      let iconic = unsafe { IsIconic(cur) }.as_bool();
      if cur != bar && visible && !iconic && !is_cloaked(cur) {
        let class_name = window_class(cur);
        if !is_shell_or_desktop_class(&class_name) {
          if let Some(window_rect) = visible_window_rect(cur) {
            if rects_overlap(window_rect, bar_rect)
              && rect_covers_monitor(window_rect, monitor)
            {
              hits.push(FullscreenHit {
                hwnd: cur,
                class_name,
              });
            }
          }
        }
      }
      cur = match unsafe { GetWindow(cur, GW_HWNDNEXT) } {
        Ok(next) => next,
        Err(_) => break,
      };
    }
    hits
  }

  fn format_hits(hits: &[FullscreenHit]) -> String {
    if hits.is_empty() {
      return "none".to_string();
    }
    hits
      .iter()
      .map(|hit| {
        format!("{} class={}", hwnd_hex(hit.hwnd), hit.class_name)
      })
      .collect::<Vec<_>>()
      .join("; ")
  }

  fn check_bar_restored(
    options: &ReproOptions,
    label: &str,
    bar: HWND,
    unrel: &SynthWindow,
    monitor: RECT,
    failures: &mut Vec<String>,
  ) {
    let bar_top = is_topmost(bar);
    let unrel_top = is_topmost(unrel.hwnd);
    let fg = unsafe { GetForegroundWindow() };
    let mut focused = Vec::new();
    let mut unfocused = Vec::new();
    for hit in other_fullscreen_windows(bar, monitor) {
      if hit.hwnd == fg {
        focused.push(hit);
      } else {
        unfocused.push(hit);
      }
    }
    println!(
      "after closing {label}: bar top={} rank={:?} unrel top={} focused_fullscreen={} unfocused_fullscreen={}",
      u8::from(bar_top),
      rank_of(bar),
      u8::from(unrel_top),
      format_hits(&focused),
      format_hits(&unfocused),
    );
    // Fixed Zebar keeps the bar above a pre-existing unfocused fullscreen
    // window (Moonlight on the live desktop). That is not a failure to
    // restore. With no such window left, the bar must leave the topmost
    // band. Baseline builds never promote, so they still must be
    // non-topmost.
    if options.mode == ReproMode::VerifyPass
      && focused.is_empty()
      && !unfocused.is_empty()
    {
      for hit in &unfocused {
        if !is_above(bar, hit.hwnd) {
          note(
            failures,
            format!(
              "{label}: bar is not above remaining unfocused fullscreen {} class={}",
              hwnd_hex(hit.hwnd),
              hit.class_name
            ),
          );
        }
      }
    } else if options.mode == ReproMode::VerifyPass && !focused.is_empty()
    {
      for hit in &focused {
        if is_above(bar, hit.hwnd) {
          note(
            failures,
            format!(
              "{label}: focused fullscreen {} class={} does not cover bar",
              hwnd_hex(hit.hwnd),
              hit.class_name
            ),
          );
        }
      }
    } else if bar_top {
      note(
        failures,
        format!(
          "{label}: bar did not restore non-topmost after closing game"
        ),
      );
    }
    if !unrel_top {
      note(
        failures,
        format!("{label}: unrel lost WS_EX_TOPMOST after closing game"),
      );
    }
  }

  fn raise_to_topmost(hwnd: HWND) {
    let _ = unsafe {
      SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
      )
    };
  }

  /// Bug 1: docked `zOrder: normal` bar vs borderless fullscreen z-order.
  fn run_bug1(
    options: &ReproOptions,
    bar: HWND,
    peer: &SynthWindow,
    unrel: &SynthWindow,
    mon: RECT,
    failures: &mut Vec<String>,
  ) {
    let mut witnessed_baseline = false;

    for (label, topmost_game) in
      [("normal-fs", false), ("topmost-fs", true)]
    {
      println!("\n=== Scenario: {label} (topmost={topmost_game}) ===");
      let ex = if topmost_game {
        WS_EX_TOPMOST
      } else {
        Default::default()
      };
      let game =
        SynthWindow::create(label, mon, WS_POPUP | WS_VISIBLE, ex);
      // A new WS_EX_TOPMOST fullscreen window is inserted above `unrel`.
      // Put `unrel` back at the top of the topmost band so the
      // unrel-above-bar check is actually reachable.
      if topmost_game {
        raise_to_topmost(unrel.hwnd);
      }
      pump_ms(120);

      for cycle in 1..=BUG1_CYCLES {
        if topmost_game {
          raise_to_topmost(unrel.hwnd);
        }
        unsafe {
          let _ = SetForegroundWindow(game.hwnd);
        }
        pump_ms(FOCUS_SETTLE_MS);
        let step = format!("cycle {cycle}a: game focused");
        report(&step, bar, &game, peer, unrel);
        let _ = check_bug1_step(
          options,
          Bug1Step::GameFocused,
          &format!("{label} {step}"),
          bar,
          game.hwnd,
          game.hwnd,
          unrel.hwnd,
          failures,
        );

        if topmost_game {
          raise_to_topmost(unrel.hwnd);
        }
        unsafe {
          let _ = SetForegroundWindow(peer.hwnd);
        }
        pump_ms(FOCUS_SETTLE_MS);
        let step =
          format!("cycle {cycle}b: peer focused (game unfocused)");
        report(&step, bar, &game, peer, unrel);
        if check_bug1_step(
          options,
          Bug1Step::GameUnfocused,
          &format!("{label} {step}"),
          bar,
          peer.hwnd,
          game.hwnd,
          unrel.hwnd,
          failures,
        ) {
          witnessed_baseline = true;
        }
      }

      if options.hold_seconds > 0 {
        println!(
          "Holding {label} open for {}s for visual/manual inspection...",
          options.hold_seconds
        );
        pump_ms(options.hold_seconds * 1000);
      }

      drop(game);
      pump_ms(FOCUS_SETTLE_MS);
      check_bar_restored(options, label, bar, unrel, mon, failures);
    }

    if options.mode == ReproMode::VerifyBaselineFail && !witnessed_baseline
    {
      note(
        failures,
        "baseline Bug 1 failure was not witnessed with real foreground"
          .to_string(),
      );
    }
  }

  fn run_scenarios(options: &ReproOptions) -> Result<(), Vec<String>> {
    let mut failures = Vec::new();

    let probe = SynthWindow::create(
      "probe",
      RECT {
        left: 0,
        top: 0,
        right: 100,
        bottom: 100,
      },
      WS_POPUP | WS_VISIBLE,
      WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
    );
    let mi = monitor_info(probe.hwnd);
    let mon = mi.rcMonitor;
    let work = mi.rcWork;
    drop(probe);

    let synth_bar = if options.self_contained {
      let bar_h = (work.top - mon.top).max(26);
      Some(SynthWindow::create(
        "synth-bar",
        RECT {
          left: mon.left,
          top: mon.top,
          right: mon.right,
          bottom: mon.top + bar_h,
        },
        WS_POPUP | WS_VISIBLE,
        WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
      ))
    } else {
      None
    };

    let bar_hwnd = match options
      .bar_hwnd
      .or_else(|| synth_bar.as_ref().map(|w| w.hwnd))
      .or_else(find_live_zebar_bar)
    {
      Some(hwnd) => hwnd,
      None => {
        return Err(vec![
          "No live Zebar window found (pass --self-contained or --bar-hwnd 0x...)"
            .to_string(),
        ]);
      }
    };

    let mut bar_rect = RECT::default();
    let _ = unsafe { GetWindowRect(bar_hwnd, &mut bar_rect) };
    println!(
      "mode={:?} self_contained={} allow_no_foreground={}",
      options.mode, options.self_contained, options.allow_no_foreground
    );
    println!(
      "Monitor: ({},{})-({},{}) work=({},{})-({},{})",
      mon.left,
      mon.top,
      mon.right,
      mon.bottom,
      work.left,
      work.top,
      work.right,
      work.bottom
    );
    println!(
      "Target bar: {} cls='{}' title='{}' rect=({},{})-({},{}) top={} rank={:?}",
      hwnd_hex(bar_hwnd),
      window_class(bar_hwnd),
      window_text(bar_hwnd),
      bar_rect.left,
      bar_rect.top,
      bar_rect.right,
      bar_rect.bottom,
      u8::from(is_topmost(bar_hwnd)),
      rank_of(bar_hwnd),
    );

    let peer_top = bar_rect.bottom.max(work.top);
    let peer = SynthWindow::create(
      "peer",
      RECT {
        left: mon.left,
        top: peer_top,
        right: mon.left + (mon.right - mon.left) / 2,
        bottom: mon.bottom,
      },
      WS_OVERLAPPEDWINDOW | WS_VISIBLE,
      Default::default(),
    );
    let unrel = SynthWindow::create(
      "unrel-top",
      RECT {
        left: mon.left + 80,
        top: mon.top,
        right: mon.left + 280,
        bottom: mon.top + 160,
      },
      WS_POPUP | WS_VISIBLE,
      WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
    );

    // Bug 1. Further bug runners can share `peer` / `unrel` / `failures`.
    run_bug1(options, bar_hwnd, &peer, &unrel, mon, &mut failures);

    if let Some(sb) = &synth_bar {
      let _ = unsafe {
        SetWindowPos(
          sb.hwnd,
          HWND_TOP,
          0,
          0,
          0,
          0,
          SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
      };
    }

    if failures.is_empty() {
      Ok(())
    } else {
      Err(failures)
    }
  }

  pub fn run() -> i32 {
    let options = match ReproOptions::parse(env::args().skip(1)) {
      Ok(options) => options,
      Err(err) => {
        eprintln!("FAIL: {err}");
        return 1;
      }
    };

    match run_scenarios(&options) {
      Ok(()) => {
        println!("PASS");
        0
      }
      Err(failures) => {
        eprintln!("{} check(s) failed", failures.len());
        1
      }
    }
  }
}
