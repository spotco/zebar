use std::{
  collections::{HashMap, HashSet},
  ffi::c_void,
  mem::size_of,
  sync::{mpsc, Mutex, OnceLock},
  thread,
};

use tracing::debug;
use windows::Win32::{
  Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM},
  Graphics::{
    Dwm::{
      DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    },
    Gdi::{
      GetMonitorInfoW, MonitorFromWindow, MONITORINFO,
      MONITOR_DEFAULTTONEAREST,
    },
  },
  System::Threading::GetCurrentThreadId,
  UI::{
    Accessibility::{SetWinEventHook, HWINEVENTHOOK},
    Shell::{
      DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass,
      ABN_FULLSCREENAPP,
    },
    WindowsAndMessaging::{
      DispatchMessageW, GetAncestor, GetClassNameW, GetForegroundWindow,
      GetMessageW, GetTopWindow, GetWindow, GetWindowLongPtrW,
      GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
      IsWindowVisible, KillTimer, PostThreadMessageW, SendMessageTimeoutW,
      SetTimer, SetWindowPos, TranslateMessage, CHILDID_SELF,
      EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
      EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW,
      EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
      EVENT_SYSTEM_MINIMIZESTART, GA_ROOT, GWL_EXSTYLE, GW_HWNDNEXT,
      HWND_NOTOPMOST, HWND_TOPMOST, MSG, OBJID_WINDOW, SMTO_ABORTIFHUNG,
      SMTO_BLOCK, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
      WINDOWPOS, WINEVENT_OUTOFCONTEXT, WM_APP, WM_NCDESTROY, WM_NULL,
      WM_TIMER, WM_WINDOWPOSCHANGED, WS_EX_TOPMOST,
    },
  },
};

use super::APPBAR_CALLBACK_MESSAGE;
use crate::widget_pack::ZOrder;

const DOCKED_BAR_SUBCLASS_ID: usize = 0x5A42_4152;
const WM_RECONCILE_IMMEDIATE: u32 = WM_APP + 0x101;
const WM_RECONCILE_DEBOUNCED: u32 = WM_APP + 0x102;
const SETTLE_TIMER_MS: u32 = 35;
const DEBOUNCE_TIMER_MS: u32 = 50;
const FULLSCREEN_EDGE_TOLERANCE_PX: i32 = 2;

static DOCKED_BARS: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();
static APPLYING_BARS: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();
static WATCHER_THREAD_ID: OnceLock<u32> = OnceLock::new();

fn docked_bars() -> &'static Mutex<HashSet<isize>> {
  DOCKED_BARS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn applying_bars() -> &'static Mutex<HashSet<isize>> {
  APPLYING_BARS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Predecessor in the normal band captured the first time a docked bar
/// leaves that band, plus whether a later no-fullscreen pass still owes
/// that bar a one-shot restore. A topmost fullscreen yield clears
/// `WS_EX_TOPMOST` without passing through
/// [`DockedBarAction::RestoreNormal`], so the flag — not the current
/// topmost bit — decides when to seat the bar back under the saved
/// predecessor.
#[derive(Clone, Copy, Debug, Default)]
struct NormalBandRestore {
  predecessor: Option<isize>,
  pending: bool,
}

static NORMAL_BAND_RESTORE: OnceLock<
  Mutex<HashMap<isize, NormalBandRestore>>,
> = OnceLock::new();

fn normal_band_restore_map(
) -> &'static Mutex<HashMap<isize, NormalBandRestore>> {
  NORMAL_BAND_RESTORE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenRect {
  pub left: i32,
  pub top: i32,
  pub right: i32,
  pub bottom: i32,
}

impl ScreenRect {
  pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
    Self {
      left,
      top,
      right,
      bottom,
    }
  }

  pub const fn width(&self) -> i32 {
    self.right - self.left
  }

  pub const fn height(&self) -> i32 {
    self.bottom - self.top
  }

  pub const fn is_empty(&self) -> bool {
    self.width() <= 0 || self.height() <= 0
  }

  pub const fn overlaps(&self, other: &Self) -> bool {
    !self.is_empty()
      && !other.is_empty()
      && self.left < other.right
      && self.right > other.left
      && self.top < other.bottom
      && self.bottom > other.top
  }

  pub const fn covers_with_tolerance(
    &self,
    other: &Self,
    tolerance: i32,
  ) -> bool {
    !self.is_empty()
      && !other.is_empty()
      && self.left <= other.left + tolerance
      && self.top <= other.top + tolerance
      && self.right >= other.right - tolerance
      && self.bottom >= other.bottom - tolerance
  }
}

impl From<RECT> for ScreenRect {
  fn from(rect: RECT) -> Self {
    Self::new(rect.left, rect.top, rect.right, rect.bottom)
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedWindow {
  pub hwnd: isize,
  pub rect: ScreenRect,
  pub is_topmost: bool,
  pub is_visible: bool,
  pub is_minimized: bool,
  pub is_cloaked: bool,
  pub is_shell_or_desktop: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockedBarSnapshot {
  pub bar_hwnd: isize,
  pub bar_rect: ScreenRect,
  pub monitor_rect: ScreenRect,
  pub foreground_hwnd: Option<isize>,
  pub windows_top_to_bottom: Vec<ObservedWindow>,
  pub excluded_bar_hwnds: Vec<isize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DockedBarAction {
  NoOp,
  YieldBehindFocusedFullscreen {
    fullscreen_hwnd: isize,
    fullscreen_is_topmost: bool,
  },
  PromoteAboveUnfocusedFullscreen {
    /// Candidate unrelated topmost windows above `target_fullscreen`,
    /// ordered from lowest (closest to `target_fullscreen`) to highest.
    /// Placing the bar after the first accepted candidate keeps unrelated
    /// topmost windows above the bar while keeping the bar above the
    /// unfocused fullscreen window.
    anchor_candidates: Vec<isize>,
    target_fullscreen: isize,
  },
  RestoreNormal,
}

pub fn is_fullscreen_covering_monitor(
  window: &ObservedWindow,
  monitor_rect: &ScreenRect,
  bar_rect: &ScreenRect,
) -> bool {
  window.is_visible
    && !window.is_minimized
    && !window.is_cloaked
    && !window.is_shell_or_desktop
    && window.rect.overlaps(bar_rect)
    && window
      .rect
      .covers_with_tolerance(monitor_rect, FULLSCREEN_EDGE_TOLERANCE_PX)
}

/// Computes the minimal z-order adjustment for one docked `zOrder: normal`
/// AppBar on its monitor.
///
/// - When a fullscreen window covering this bar's monitor owns foreground,
///   the bar yields behind it (non-topmost) so the focused game covers the
///   bar.
/// - When no fullscreen window covering this bar's monitor owns foreground
///   but at least one visible fullscreen window covers this monitor, the
///   bar is promoted into the topmost band directly above that unfocused
///   fullscreen window (and below unrelated topmost windows above it)
///   without activating or demoting any other window. A bar already in
///   that band is left alone only when every unrelated topmost window
///   above the fullscreen window is still above the bar; if the bar
///   overshot those windows, it is re-anchored beneath them.
/// - When no visible fullscreen window covers this monitor, a temporarily
///   promoted bar returns to non-topmost (`zOrder: normal`).
pub fn compute_docked_bar_action(
  snapshot: &DockedBarSnapshot,
) -> DockedBarAction {
  let Some((bar_rank, bar_window)) = snapshot
    .windows_top_to_bottom
    .iter()
    .enumerate()
    .find(|(_, w)| w.hwnd == snapshot.bar_hwnd)
  else {
    return DockedBarAction::NoOp;
  };

  if !bar_window.is_visible || bar_window.is_cloaked {
    return DockedBarAction::NoOp;
  }

  let Some(foreground_hwnd) = snapshot.foreground_hwnd else {
    return DockedBarAction::NoOp;
  };

  let fullscreen_windows: Vec<(usize, &ObservedWindow)> = snapshot
    .windows_top_to_bottom
    .iter()
    .enumerate()
    .filter(|(_, w)| {
      w.hwnd != snapshot.bar_hwnd
        && !snapshot.excluded_bar_hwnds.contains(&w.hwnd)
        && is_fullscreen_covering_monitor(
          w,
          &snapshot.monitor_rect,
          &snapshot.bar_rect,
        )
    })
    .collect();

  if let Some(&(fg_rank, fg_window)) = fullscreen_windows
    .iter()
    .find(|(_, w)| w.hwnd == foreground_hwnd)
  {
    if !bar_window.is_topmost && bar_rank > fg_rank {
      return DockedBarAction::NoOp;
    }

    return DockedBarAction::YieldBehindFocusedFullscreen {
      fullscreen_hwnd: fg_window.hwnd,
      fullscreen_is_topmost: fg_window.is_topmost,
    };
  }

  if let Some(&(top_fs_rank, top_fs)) = fullscreen_windows.first() {
    let fullscreen_set: HashSet<isize> =
      fullscreen_windows.iter().map(|(_, w)| w.hwnd).collect();
    let anchor_candidates: Vec<isize> = snapshot.windows_top_to_bottom
      [..top_fs_rank]
      .iter()
      .rev()
      .filter(|w| {
        w.hwnd != snapshot.bar_hwnd
          && !snapshot.excluded_bar_hwnds.contains(&w.hwnd)
          && w.is_topmost
          && w.is_visible
          && !w.is_cloaked
          && !w.is_minimized
          && !w.is_shell_or_desktop
          && !fullscreen_set.contains(&w.hwnd)
          && w.rect.overlaps(&snapshot.bar_rect)
      })
      .map(|w| w.hwnd)
      .collect();

    // Already above the fullscreen window in the topmost band. Skip
    // only when that did not bury an unrelated topmost window that
    // belongs above the bar. A partial promote (HWND_TOPMOST without
    // the follow-up insert-after) lands here; returning NoOp would
    // make the settle pass keep the unrelated window behind the bar.
    if bar_window.is_topmost && bar_rank < top_fs_rank {
      let unrelated_below_bar = snapshot.windows_top_to_bottom
        [bar_rank + 1..top_fs_rank]
        .iter()
        .any(|w| anchor_candidates.contains(&w.hwnd));
      if !unrelated_below_bar {
        return DockedBarAction::NoOp;
      }
    }

    return DockedBarAction::PromoteAboveUnfocusedFullscreen {
      anchor_candidates,
      target_fullscreen: top_fs.hwnd,
    };
  }

  if bar_window.is_topmost {
    DockedBarAction::RestoreNormal
  } else {
    DockedBarAction::NoOp
  }
}

/// Returns whether a widget should participate in dynamic docked-AppBar
/// z-order management.
///
/// Only edge-docked widgets with default (`ZOrder::Normal`) stacking
/// participate; explicit `ZOrder::TopMost`, `ZOrder::BottomMost`, and
/// undocked widgets keep their configured static z-order.
pub const fn should_manage_docked_bar_z_order(
  dock_to_edge_enabled: bool,
  z_order: &ZOrder,
) -> bool {
  dock_to_edge_enabled && matches!(z_order, ZOrder::Normal)
}

/// Registers a docked `zOrder: normal` AppBar HWND for dynamic z-order
/// management and schedules an initial reconciliation.
///
/// Must be accompanied by [`install_docked_bar_subclass`] on the HWND's
/// owning UI thread so AppBar callbacks (`ABN_FULLSCREENAPP`) and external
/// z-order changes (`WM_WINDOWPOSCHANGED`) are observed.
pub fn register_docked_bar(window_handle: isize) {
  {
    let mut bars = docked_bars()
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    bars.insert(window_handle);
  }

  ensure_watcher_thread();
  request_reconcile(WM_RECONCILE_IMMEDIATE);
}

/// Installs the Win32 subclass on a docked bar HWND.
///
/// Must be called on the thread that created `window_handle`.
pub fn install_docked_bar_subclass(window_handle: isize) {
  let hwnd = HWND(window_handle as *mut c_void);
  if !unsafe { IsWindow(hwnd) }.as_bool() {
    return;
  }

  let _ = unsafe {
    SetWindowSubclass(
      hwnd,
      Some(docked_bar_subclass_proc),
      DOCKED_BAR_SUBCLASS_ID,
      0,
    )
  };
}

/// Unregisters a docked bar HWND from dynamic z-order management.
pub fn unregister_docked_bar(window_handle: isize) {
  {
    let mut bars = docked_bars()
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    bars.remove(&window_handle);
  }
  forget_normal_band_restore(window_handle);

  let hwnd = HWND(window_handle as *mut c_void);
  if unsafe { IsWindow(hwnd) }.as_bool() {
    let owner_tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if owner_tid != 0 && owner_tid == unsafe { GetCurrentThreadId() } {
      let _ = unsafe {
        RemoveWindowSubclass(
          hwnd,
          Some(docked_bar_subclass_proc),
          DOCKED_BAR_SUBCLASS_ID,
        )
      };
    }
  }
}

/// Reconciles one docked bar HWND against the live Win32 window list using
/// the supplied foreground HWND (or `live_foreground_hwnd()` in
/// production).
pub fn reconcile_docked_bar_with_foreground(
  bar_hwnd: isize,
  foreground_hwnd: Option<isize>,
) -> DockedBarAction {
  reconcile_docked_bar_excluding(bar_hwnd, foreground_hwnd, &[])
}

/// Test-only reconciliation. `extra_excluded` HWNDs are ignored as
/// fullscreen windows and as z-order anchors, the same way other
/// registered docked bars are. Native tests pass fullscreen HWNDs that
/// were already visible before the test created its own windows.
#[cfg(test)]
fn reconcile_docked_bar_with_foreground_excluding(
  bar_hwnd: isize,
  foreground_hwnd: Option<isize>,
  extra_excluded: &[isize],
) -> DockedBarAction {
  reconcile_docked_bar_excluding(bar_hwnd, foreground_hwnd, extra_excluded)
}

fn reconcile_docked_bar_excluding(
  bar_hwnd: isize,
  foreground_hwnd: Option<isize>,
  extra_excluded: &[isize],
) -> DockedBarAction {
  let mut excluded_bars: Vec<isize> = docked_bars()
    .lock()
    .unwrap_or_else(|poison| poison.into_inner())
    .iter()
    .copied()
    .collect();
  for &hwnd in extra_excluded {
    if !excluded_bars.contains(&hwnd) {
      excluded_bars.push(hwnd);
    }
  }

  let Some(snapshot) =
    snapshot_for_bar(bar_hwnd, foreground_hwnd, &excluded_bars)
  else {
    return DockedBarAction::NoOp;
  };

  let action = with_normal_band_restore(
    bar_hwnd,
    &snapshot,
    compute_docked_bar_action(&snapshot),
  );
  if action != DockedBarAction::NoOp {
    debug!(
      "Docked bar {:?} z-order action={:?} (fg={:?})",
      bar_hwnd, action, snapshot.foreground_hwnd
    );
    apply_docked_bar_action(bar_hwnd, &action);
  }
  action
}

/// How many extra reconciles to run after the watcher first sees a
/// fullscreen HWND, and after an apply that did not stick.
///
/// 16 × 35ms covers the repro's 120ms post-create pump plus the
/// foreground transition that follows it. A one-shot settle does not:
/// creation's show/location reconcile runs while that popup is not yet
/// foreground, and the live desktop then left the topmost bar in place
/// for the whole first focus interval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SettleBurst {
  remaining: u32,
}

impl SettleBurst {
  const NEW_FULLSCREEN_TICKS: u32 = 16;
  const UNRESOLVED_TICKS: u32 = 4;

  fn on_immediate(self, new_fullscreen: bool, unresolved: bool) -> Self {
    self.extend(new_fullscreen, unresolved, true)
  }

  fn on_debounced(self, new_fullscreen: bool, unresolved: bool) -> Self {
    self.extend(new_fullscreen, unresolved, false)
  }

  fn on_tick(self, new_fullscreen: bool) -> Self {
    // Ticks only count down. Refilling on `unresolved` here would retry
    // a stuck apply forever. A new fullscreen HWND still starts a full
    // burst, because that is the creation race this timer exists for.
    let next = Self {
      remaining: self.remaining.saturating_sub(1),
    };
    if new_fullscreen {
      next.extend(true, false, false)
    } else {
      next
    }
  }

  fn extend(
    mut self,
    new_fullscreen: bool,
    unresolved: bool,
    follow_up: bool,
  ) -> Self {
    if new_fullscreen {
      self.remaining = Self::NEW_FULLSCREEN_TICKS;
    } else if unresolved {
      self.remaining = self.remaining.max(Self::UNRESOLVED_TICKS);
    } else if follow_up {
      self.remaining = self.remaining.max(1);
    }
    self
  }

  fn pending(self) -> bool {
    self.remaining > 0
  }
}

#[cfg(test)]
static TEST_FOREGROUND: Mutex<Option<Option<isize>>> = Mutex::new(None);

/// Held by the watcher for a whole reconcile, and by native tests for
/// their whole body (except the test that pumps the watcher). Stops a
/// reconcile that already copied a bar HWND from `SetWindowPos`-ing a
/// window that reused that HWND after the bar was destroyed.
#[cfg(test)]
static WATCHER_APPLY_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
fn lock_watcher_apply() -> std::sync::MutexGuard<'static, ()> {
  WATCHER_APPLY_LOCK
    .lock()
    .unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
static TEST_BURST_REMAINING: std::sync::atomic::AtomicU32 =
  std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
struct TestForeground {
  prev: Option<Option<isize>>,
}

#[cfg(test)]
fn force_test_foreground(hwnd: Option<isize>) -> TestForeground {
  let mut slot = TEST_FOREGROUND
    .lock()
    .unwrap_or_else(|poison| poison.into_inner());
  let prev = *slot;
  *slot = Some(hwnd);
  TestForeground { prev }
}

#[cfg(test)]
impl Drop for TestForeground {
  fn drop(&mut self) {
    if let Ok(mut slot) = TEST_FOREGROUND.lock() {
      *slot = self.prev;
    }
  }
}

fn publish_burst_remaining(remaining: u32) {
  #[cfg(test)]
  TEST_BURST_REMAINING
    .store(remaining, std::sync::atomic::Ordering::SeqCst);
  #[cfg(not(test))]
  let _ = remaining;
}

#[cfg(test)]
fn test_burst_remaining() -> u32 {
  TEST_BURST_REMAINING.load(std::sync::atomic::Ordering::SeqCst)
}

fn snapshot_fullscreen_hwnds(snapshot: &DockedBarSnapshot) -> Vec<isize> {
  snapshot
    .windows_top_to_bottom
    .iter()
    .filter(|window| {
      window.hwnd != snapshot.bar_hwnd
        && !snapshot.excluded_bar_hwnds.contains(&window.hwnd)
        && is_fullscreen_covering_monitor(
          window,
          &snapshot.monitor_rect,
          &snapshot.bar_rect,
        )
    })
    .map(|window| window.hwnd)
    .collect()
}

/// Reconciles every registered bar. Returns whether any bar still needs
/// a change after apply, and whether a fullscreen HWND appeared that was
/// not in `seen_fullscreen`.
fn reconcile_registered_bars(
  seen_fullscreen: &mut HashSet<isize>,
) -> (bool, bool) {
  #[cfg(test)]
  let _watcher_apply = lock_watcher_apply();

  let bars: Vec<isize> = {
    let mut guard = docked_bars()
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    guard
      .retain(|&h| unsafe { IsWindow(HWND(h as *mut c_void)) }.as_bool());
    guard.iter().copied().collect()
  };

  if bars.is_empty() {
    seen_fullscreen.clear();
    return (false, false);
  }

  let fg = live_foreground_hwnd();
  let mut current_fullscreen = HashSet::new();
  let mut unresolved = false;

  for &bar_hwnd in &bars {
    let action = reconcile_docked_bar_with_foreground(bar_hwnd, fg);
    let Some(latest) = snapshot_for_bar(bar_hwnd, fg, &bars) else {
      if action != DockedBarAction::NoOp {
        unresolved = true;
      }
      continue;
    };
    if action != DockedBarAction::NoOp
      && compute_docked_bar_action(&latest) != DockedBarAction::NoOp
    {
      unresolved = true;
    }
    current_fullscreen.extend(snapshot_fullscreen_hwnds(&latest));
  }

  let new_fullscreen = current_fullscreen
    .iter()
    .any(|hwnd| !seen_fullscreen.contains(hwnd));
  *seen_fullscreen = current_fullscreen;
  (unresolved, new_fullscreen)
}

/// `GetForegroundWindow` can return a child (swap-chain / WebView
/// content). Fullscreen windows are enumerated as top-level HWNDs, so
/// compare against the root. `GetAncestor` does not send a message; a null
/// result keeps `hwnd`.
fn root_foreground_hwnd(raw: isize) -> isize {
  let hwnd = HWND(raw as *mut c_void);
  if hwnd.0.is_null() {
    return raw;
  }
  let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
  if root.0.is_null() {
    raw
  } else {
    root.0 as isize
  }
}

fn live_foreground_hwnd() -> Option<isize> {
  #[cfg(test)]
  {
    // Tests inject an already-resolved HWND. Do not replace that override
    // with `GetForegroundWindow` + `GA_ROOT`.
    if let Ok(slot) = TEST_FOREGROUND.lock() {
      if let Some(forced) = *slot {
        return forced;
      }
    }
  }

  let hwnd = unsafe { GetForegroundWindow() };
  if hwnd.0.is_null() {
    None
  } else {
    Some(root_foreground_hwnd(hwnd.0 as isize))
  }
}

fn ensure_watcher_thread() -> u32 {
  *WATCHER_THREAD_ID.get_or_init(|| {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new()
      .name("zebar-docked-z-order".to_string())
      .spawn(move || watcher_thread_main(tx));
    rx.recv().unwrap_or(0)
  })
}

fn request_reconcile(msg: u32) {
  let tid = ensure_watcher_thread();
  if tid != 0 {
    let _ = unsafe { PostThreadMessageW(tid, msg, WPARAM(0), LPARAM(0)) };
  }
}

fn watcher_thread_main(ready_tx: mpsc::Sender<u32>) {
  let tid = unsafe { GetCurrentThreadId() };

  // Create the thread's message queue before installing hooks or
  // publishing `tid`.
  let mut msg = MSG::default();
  unsafe {
    let _ = windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
      &mut msg,
      HWND(std::ptr::null_mut()),
      0,
      0,
      windows::Win32::UI::WindowsAndMessaging::PM_NOREMOVE,
    );
  }

  let _hooks = unsafe {
    [
      SetWinEventHook(
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_FOREGROUND,
        None,
        Some(win_event_proc),
        0,
        0,
        WINEVENT_OUTOFCONTEXT,
      ),
      SetWinEventHook(
        EVENT_SYSTEM_MINIMIZESTART,
        EVENT_SYSTEM_MINIMIZEEND,
        None,
        Some(win_event_proc),
        0,
        0,
        WINEVENT_OUTOFCONTEXT,
      ),
      SetWinEventHook(
        EVENT_OBJECT_DESTROY,
        EVENT_OBJECT_HIDE,
        None,
        Some(win_event_proc),
        0,
        0,
        WINEVENT_OUTOFCONTEXT,
      ),
      SetWinEventHook(
        EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_OBJECT_LOCATIONCHANGE,
        None,
        Some(win_event_proc),
        0,
        0,
        WINEVENT_OUTOFCONTEXT,
      ),
    ]
  };

  let _ = ready_tx.send(tid);

  let mut seen_fullscreen = HashSet::new();
  let mut burst = SettleBurst::default();
  let mut settle_timer_id: usize = 0;
  let mut debounce_timer_id: usize = 0;
  publish_burst_remaining(0);

  while unsafe { GetMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0) }
    .as_bool()
  {
    match msg.message {
      WM_RECONCILE_IMMEDIATE => {
        let (unresolved, new_fullscreen) =
          reconcile_registered_bars(&mut seen_fullscreen);
        burst = burst.on_immediate(new_fullscreen, unresolved);
        publish_burst_remaining(burst.remaining);
        arm_settle_timer(&mut settle_timer_id, burst.pending());
      }
      WM_RECONCILE_DEBOUNCED => {
        if debounce_timer_id == 0 {
          debounce_timer_id =
            unsafe { SetTimer(None, 0, DEBOUNCE_TIMER_MS, None) };
        }
      }
      WM_TIMER => {
        let timer_id = msg.wParam.0;
        if timer_id == settle_timer_id && settle_timer_id != 0 {
          let _ = unsafe { KillTimer(None, settle_timer_id) };
          settle_timer_id = 0;
          let (_unresolved, new_fullscreen) =
            reconcile_registered_bars(&mut seen_fullscreen);
          burst = burst.on_tick(new_fullscreen);
          publish_burst_remaining(burst.remaining);
          arm_settle_timer(&mut settle_timer_id, burst.pending());
        } else if timer_id == debounce_timer_id && debounce_timer_id != 0 {
          let _ = unsafe { KillTimer(None, debounce_timer_id) };
          debounce_timer_id = 0;
          let (unresolved, new_fullscreen) =
            reconcile_registered_bars(&mut seen_fullscreen);
          burst = burst.on_debounced(new_fullscreen, unresolved);
          publish_burst_remaining(burst.remaining);
          arm_settle_timer(&mut settle_timer_id, burst.pending());
        }
      }
      _ => unsafe {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
      },
    }
  }
}

fn arm_settle_timer(timer_id: &mut usize, pending: bool) {
  if !pending {
    return;
  }
  if *timer_id != 0 {
    let _ = unsafe { KillTimer(None, *timer_id) };
  }
  *timer_id = unsafe { SetTimer(None, 0, SETTLE_TIMER_MS, None) };
}

unsafe extern "system" fn win_event_proc(
  _hook: HWINEVENTHOOK,
  event: u32,
  hwnd: HWND,
  id_object: i32,
  id_child: i32,
  _event_thread: u32,
  _event_time: u32,
) {
  if event == EVENT_SYSTEM_FOREGROUND
    || event == EVENT_SYSTEM_MINIMIZESTART
    || event == EVENT_SYSTEM_MINIMIZEEND
  {
    request_reconcile(WM_RECONCILE_IMMEDIATE);
    return;
  }

  if id_object != OBJID_WINDOW.0
    || id_child != CHILDID_SELF as i32
    || hwnd.0.is_null()
  {
    return;
  }

  let raw_hwnd = hwnd.0 as isize;
  let is_tracked_bar = docked_bars()
    .lock()
    .map(|bars| bars.contains(&raw_hwnd))
    .unwrap_or(false);
  if is_tracked_bar {
    return;
  }

  if event == EVENT_OBJECT_DESTROY
    || event == EVENT_OBJECT_SHOW
    || event == EVENT_OBJECT_HIDE
    || event == EVENT_OBJECT_LOCATIONCHANGE
  {
    request_reconcile(WM_RECONCILE_DEBOUNCED);
  }
}

unsafe extern "system" fn docked_bar_subclass_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
  _uid_subclass: usize,
  _dw_ref_data: usize,
) -> LRESULT {
  let raw_hwnd = hwnd.0 as isize;

  if msg == APPBAR_CALLBACK_MESSAGE {
    if wparam.0 as u32 == ABN_FULLSCREENAPP {
      request_reconcile(WM_RECONCILE_IMMEDIATE);
    }
  } else if msg == WM_WINDOWPOSCHANGED && lparam.0 != 0 {
    let wp = &*(lparam.0 as *const WINDOWPOS);
    let z_order_changed = (wp.flags & SWP_NOZORDER).0 == 0;
    let self_applying = applying_bars()
      .lock()
      .map(|bars| bars.contains(&raw_hwnd))
      .unwrap_or(false);
    if z_order_changed && !self_applying {
      request_reconcile(WM_RECONCILE_DEBOUNCED);
    }
  } else if msg == WM_NCDESTROY {
    if let Ok(mut bars) = docked_bars().lock() {
      bars.remove(&raw_hwnd);
    }
    forget_normal_band_restore(raw_hwnd);
    let _ = RemoveWindowSubclass(
      hwnd,
      Some(docked_bar_subclass_proc),
      DOCKED_BAR_SUBCLASS_ID,
    );
  }

  DefSubclassProc(hwnd, msg, wparam, lparam)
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

fn window_class_name(hwnd: HWND) -> String {
  let mut buf = [0u16; 128];
  let len = unsafe { GetClassNameW(hwnd, &mut buf) };
  if len <= 0 {
    String::new()
  } else {
    String::from_utf16_lossy(&buf[..len as usize])
  }
}

fn is_window_topmost(hwnd: HWND) -> bool {
  unsafe { IsWindow(hwnd) }.as_bool()
    && (unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) }
      & WS_EX_TOPMOST.0 as isize)
      != 0
}

fn is_window_cloaked(hwnd: HWND) -> bool {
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

fn visible_window_rect(hwnd: HWND) -> Option<ScreenRect> {
  let mut rect = RECT::default();
  let dwm_ok = unsafe {
    DwmGetWindowAttribute(
      hwnd,
      DWMWA_EXTENDED_FRAME_BOUNDS,
      (&mut rect as *mut RECT).cast::<c_void>(),
      size_of::<RECT>() as u32,
    )
  };
  if dwm_ok.is_ok() {
    let sr = ScreenRect::from(rect);
    if !sr.is_empty() {
      return Some(sr);
    }
  }

  let mut win_rect = RECT::default();
  if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_ok() {
    let sr = ScreenRect::from(win_rect);
    if !sr.is_empty() {
      return Some(sr);
    }
  }

  None
}

fn monitor_rect_for_window(hwnd: HWND) -> Option<ScreenRect> {
  let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
  if hmon.0.is_null() {
    return None;
  }
  let mut info = MONITORINFO {
    cbSize: size_of::<MONITORINFO>() as u32,
    ..Default::default()
  };
  let ok: BOOL = unsafe { GetMonitorInfoW(hmon, &mut info) };
  if !ok.as_bool() {
    return None;
  }
  Some(ScreenRect::from(info.rcMonitor))
}

fn snapshot_for_bar(
  bar_hwnd: isize,
  foreground_hwnd: Option<isize>,
  excluded_bars: &[isize],
) -> Option<DockedBarSnapshot> {
  let bar = HWND(bar_hwnd as *mut c_void);
  if !unsafe { IsWindow(bar) }.as_bool() {
    return None;
  }

  let bar_rect = visible_window_rect(bar)?;
  let monitor_rect = monitor_rect_for_window(bar)?;

  let mut windows_top_to_bottom = Vec::new();
  let mut cur = unsafe { GetTopWindow(None) }.ok()?;

  while !cur.0.is_null() {
    let raw = cur.0 as isize;
    let is_bar = raw == bar_hwnd;
    let is_visible = unsafe { IsWindowVisible(cur) }.as_bool();

    if is_bar || is_visible {
      let is_minimized = unsafe { IsIconic(cur) }.as_bool();
      let is_cloaked = is_window_cloaked(cur);
      if is_bar || (!is_minimized && !is_cloaked) {
        if let Some(rect) = visible_window_rect(cur) {
          let class_name = if is_bar {
            String::new()
          } else {
            window_class_name(cur)
          };
          windows_top_to_bottom.push(ObservedWindow {
            hwnd: raw,
            rect,
            is_topmost: is_window_topmost(cur),
            is_visible,
            is_minimized,
            is_cloaked,
            is_shell_or_desktop: !is_bar
              && is_shell_or_desktop_class(&class_name),
          });
        }
      }
    }

    cur = match unsafe { GetWindow(cur, GW_HWNDNEXT) } {
      Ok(next) => next,
      Err(_) => break,
    };
  }

  Some(DockedBarSnapshot {
    bar_hwnd,
    bar_rect,
    monitor_rect,
    // Child foreground HWNDs (owned content, swap chains) are not in the
    // top-level list. Resolve them before policy comparison. Real
    // `GetForegroundWindow` results are also rooted in
    // `live_foreground_hwnd`; doing it here covers direct reconcile
    // callers. Top-level HWNDs are unchanged.
    foreground_hwnd: foreground_hwnd.map(root_foreground_hwnd),
    windows_top_to_bottom,
    excluded_bar_hwnds: excluded_bars.to_vec(),
  })
}

fn native_rank(target: isize) -> Option<usize> {
  let mut cur = unsafe { GetTopWindow(None) }.ok()?;
  let mut rank = 0usize;
  while !cur.0.is_null() {
    if cur.0 as isize == target {
      return Some(rank);
    }
    cur = match unsafe { GetWindow(cur, GW_HWNDNEXT) } {
      Ok(next) => next,
      Err(_) => break,
    };
    rank += 1;
  }
  None
}

fn window_is_above(upper: isize, lower: isize) -> bool {
  matches!(
    (native_rank(upper), native_rank(lower)),
    (Some(u), Some(l)) if u < l
  )
}

struct ApplyingGuard(isize);

impl ApplyingGuard {
  fn new(hwnd: isize) -> Self {
    if let Ok(mut bars) = applying_bars().lock() {
      bars.insert(hwnd);
    }
    Self(hwnd)
  }
}

impl Drop for ApplyingGuard {
  fn drop(&mut self) {
    if let Ok(mut bars) = applying_bars().lock() {
      bars.remove(&self.0);
    }
  }
}

fn hwnd_is_responsive(hwnd: HWND) -> bool {
  if !unsafe { IsWindow(hwnd) }.as_bool() {
    return false;
  }
  let owner_tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
  if owner_tid == 0 {
    return false;
  }
  if owner_tid == unsafe { GetCurrentThreadId() } {
    return true;
  }
  let mut result: usize = 0;
  unsafe {
    SendMessageTimeoutW(
      hwnd,
      WM_NULL,
      WPARAM(0),
      LPARAM(0),
      SMTO_ABORTIFHUNG | SMTO_BLOCK,
      50,
      Some(&mut result),
    )
    .0 != 0
  }
}

#[cfg(test)]
fn test_zorder_log() -> &'static Mutex<Vec<(isize, isize)>> {
  static LOG: Mutex<Vec<(isize, isize)>> = Mutex::new(Vec::new());
  &LOG
}

fn place_bar_z_order(
  bar: HWND,
  insert_after: HWND,
) -> windows::core::Result<()> {
  #[cfg(test)]
  {
    let mut log = test_zorder_log()
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    log.push((bar.0 as isize, insert_after.0 as isize));
  }
  let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
  unsafe { SetWindowPos(bar, insert_after, 0, 0, 0, 0, flags) }
}

fn forget_normal_band_restore(bar_hwnd: isize) {
  let Some(states) = NORMAL_BAND_RESTORE.get() else {
    return;
  };
  let mut states =
    states.lock().unwrap_or_else(|poison| poison.into_inner());
  states.remove(&bar_hwnd);
}

fn normal_band_restore_pending(bar_hwnd: isize) -> bool {
  normal_band_restore_map()
    .lock()
    .unwrap_or_else(|poison| poison.into_inner())
    .get(&bar_hwnd)
    .is_some_and(|state| state.pending)
}

fn take_normal_band_restore(bar_hwnd: isize) -> NormalBandRestore {
  normal_band_restore_map()
    .lock()
    .unwrap_or_else(|poison| poison.into_inner())
    .remove(&bar_hwnd)
    .unwrap_or_default()
}

fn registered_bar_hwnds() -> Vec<isize> {
  docked_bars()
    .lock()
    .unwrap_or_else(|poison| poison.into_inner())
    .iter()
    .copied()
    .collect()
}

/// Nearest visible non-topmost, non-fullscreen, non-docked window above
/// `bar_hwnd` in z-order. Captured only on the first promotion out of the
/// normal band so a later re-promote does not overwrite it with whatever
/// `HWND_NOTOPMOST` parked above the bar.
fn find_normal_band_predecessor(bar_hwnd: isize) -> Option<isize> {
  let excluded = registered_bar_hwnds();
  let snapshot = snapshot_for_bar(bar_hwnd, None, &excluded)?;
  let bar_rank = snapshot
    .windows_top_to_bottom
    .iter()
    .position(|window| window.hwnd == bar_hwnd)?;
  let fullscreen: HashSet<isize> = snapshot
    .windows_top_to_bottom
    .iter()
    .filter(|window| {
      window.hwnd != bar_hwnd
        && !snapshot.excluded_bar_hwnds.contains(&window.hwnd)
        && is_fullscreen_covering_monitor(
          window,
          &snapshot.monitor_rect,
          &snapshot.bar_rect,
        )
    })
    .map(|window| window.hwnd)
    .collect();

  snapshot.windows_top_to_bottom[..bar_rank]
    .iter()
    .rev()
    .find(|window| {
      window.hwnd != bar_hwnd
        && !window.is_topmost
        && window.is_visible
        && !window.is_minimized
        && !window.is_cloaked
        && !window.is_shell_or_desktop
        && !excluded.contains(&window.hwnd)
        && !fullscreen.contains(&window.hwnd)
    })
    .map(|window| window.hwnd)
}

fn remember_normal_band_predecessor(bar_hwnd: isize) {
  {
    let states = normal_band_restore_map()
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    if states.get(&bar_hwnd).is_some_and(|state| state.pending) {
      return;
    }
  }

  let predecessor = find_normal_band_predecessor(bar_hwnd);
  let mut states = normal_band_restore_map()
    .lock()
    .unwrap_or_else(|poison| poison.into_inner());
  let entry = states.entry(bar_hwnd).or_default();
  if entry.pending {
    return;
  }
  entry.predecessor = predecessor;
  entry.pending = true;
}

fn predecessor_still_valid(bar_hwnd: isize, pred: isize) -> bool {
  let hwnd = HWND(pred as *mut c_void);
  if !unsafe { IsWindow(hwnd) }.as_bool()
    || !unsafe { IsWindowVisible(hwnd) }.as_bool()
    || unsafe { IsIconic(hwnd) }.as_bool()
    || is_window_topmost(hwnd)
    || is_window_cloaked(hwnd)
  {
    return false;
  }

  let excluded = registered_bar_hwnds();
  if pred == bar_hwnd || excluded.contains(&pred) {
    return false;
  }

  let Some(snapshot) = snapshot_for_bar(bar_hwnd, None, &excluded) else {
    return false;
  };
  let Some(window) = snapshot
    .windows_top_to_bottom
    .iter()
    .find(|window| window.hwnd == pred)
  else {
    return false;
  };
  !window.is_shell_or_desktop
    && !is_fullscreen_covering_monitor(
      window,
      &snapshot.monitor_rect,
      &snapshot.bar_rect,
    )
}

/// `compute_docked_bar_action` only emits
/// [`DockedBarAction::RestoreNormal`] while the bar is still topmost.
/// After a topmost-fullscreen yield the bar is already non-topmost and
/// would stay at the top of the normal band. If this bar was promoted and
/// no fullscreen window remains, restore once anyway.
fn with_normal_band_restore(
  bar_hwnd: isize,
  snapshot: &DockedBarSnapshot,
  action: DockedBarAction,
) -> DockedBarAction {
  if action != DockedBarAction::NoOp
    || !normal_band_restore_pending(bar_hwnd)
  {
    return action;
  }

  let Some(bar) = snapshot
    .windows_top_to_bottom
    .iter()
    .find(|window| window.hwnd == bar_hwnd)
  else {
    return action;
  };
  if !bar.is_visible || bar.is_cloaked {
    return action;
  }

  let fullscreen_remains =
    snapshot.windows_top_to_bottom.iter().any(|window| {
      window.hwnd != bar_hwnd
        && !snapshot.excluded_bar_hwnds.contains(&window.hwnd)
        && is_fullscreen_covering_monitor(
          window,
          &snapshot.monitor_rect,
          &snapshot.bar_rect,
        )
    });
  if fullscreen_remains {
    action
  } else {
    DockedBarAction::RestoreNormal
  }
}

fn anchor_still_topmost(anchors: &[isize]) -> bool {
  anchors
    .iter()
    .any(|&anchor| is_window_topmost(HWND(anchor as *mut c_void)))
}

fn bar_is_seated_under_anchor(
  bar: HWND,
  bar_hwnd: isize,
  anchor: isize,
  target_fullscreen: isize,
) -> bool {
  is_window_topmost(bar)
    && window_is_above(bar_hwnd, target_fullscreen)
    && window_is_above(anchor, bar_hwnd)
}

pub fn apply_docked_bar_action(bar_hwnd: isize, action: &DockedBarAction) {
  let bar = HWND(bar_hwnd as *mut c_void);
  if !unsafe { IsWindow(bar) }.as_bool() {
    return;
  }

  let _guard = ApplyingGuard::new(bar_hwnd);
  // Synchronous SetWindowPos applies each step before the next one runs,
  // on the watcher thread as well as the owner thread. SWP_ASYNCWINDOWPOS
  // returns before the owner applies the call, so a cross-thread caller
  // cannot tell whether the bar actually changed bands, and a follow-up
  // insert can land while the window is still in the old band. The
  // applying flag is set before the call and cleared after it returns,
  // which covers WM_WINDOWPOSCHANGED delivered inline to the owner. A hung
  // owner is skipped so the watcher cannot block; the settle timer
  // retries.
  //
  // Inserting after a topmost anchor messages the bar, not the anchor, and
  // places the bar in the topmost band directly under that anchor. Do not
  // call HWND_TOPMOST first when an anchor exists: that covers the anchor
  // when the insert cannot be verified.
  //
  // Inserting a topmost bar after a non-topmost fullscreen window does not
  // clear WS_EX_TOPMOST; that yield path follows up with HWND_NOTOPMOST.
  let bar_tid = unsafe { GetWindowThreadProcessId(bar, None) };
  let is_cross_thread =
    bar_tid != 0 && bar_tid != unsafe { GetCurrentThreadId() };
  if is_cross_thread && !hwnd_is_responsive(bar) {
    debug!(
      "Skipping docked bar {:?} z-order apply; owner thread is not responding",
      bar_hwnd
    );
    return;
  }

  match action {
    DockedBarAction::NoOp => {}
    DockedBarAction::YieldBehindFocusedFullscreen {
      fullscreen_hwnd,
      fullscreen_is_topmost,
    } => {
      if *fullscreen_is_topmost {
        let _ = place_bar_z_order(bar, HWND_NOTOPMOST);
      } else {
        let fs = HWND(*fullscreen_hwnd as *mut c_void);
        let placed = place_bar_z_order(bar, fs).is_ok();
        if !placed
          || is_window_topmost(bar)
          || !window_is_above(*fullscreen_hwnd, bar_hwnd)
        {
          let _ = place_bar_z_order(bar, HWND_NOTOPMOST);
          // The second insert-after can still fail. Stop here.
          // HWND_BOTTOM would bury the bar under every window, and it
          // would stay there after the fullscreen window closes. The
          // settle timer retries while that window is still alive.
          let _ = place_bar_z_order(bar, fs);
        }
      }
    }
    DockedBarAction::PromoteAboveUnfocusedFullscreen {
      anchor_candidates,
      target_fullscreen,
    } => {
      if !is_window_topmost(bar) {
        remember_normal_band_predecessor(bar_hwnd);
      }

      if anchor_candidates.is_empty() {
        if !is_window_topmost(bar)
          || !window_is_above(bar_hwnd, *target_fullscreen)
        {
          let _ = place_bar_z_order(bar, HWND_TOPMOST);
        }
      } else {
        let mut anchored = false;
        for &anchor in anchor_candidates {
          let anchor_hwnd = HWND(anchor as *mut c_void);
          // Do not probe the anchor with SendMessageTimeout. Insert-after
          // only messages `bar`. Elevated topmost windows (Task Manager)
          // fail that probe and used to be skipped, leaving the bar above
          // them after a bare HWND_TOPMOST.
          let _ = place_bar_z_order(bar, anchor_hwnd);
          if bar_is_seated_under_anchor(
            bar,
            bar_hwnd,
            anchor,
            *target_fullscreen,
          ) {
            anchored = true;
            break;
          }
          // Insert-after can sit the bar directly under the anchor without
          // setting WS_EX_TOPMOST. Enter the topmost band, then seat under
          // the anchor again before returning. Stopping after the bare
          // HWND_TOPMOST is what covers the anchor.
          if !is_window_topmost(anchor_hwnd) {
            continue;
          }
          let _ = place_bar_z_order(bar, HWND_TOPMOST);
          let _ = place_bar_z_order(bar, anchor_hwnd);
          if bar_is_seated_under_anchor(
            bar,
            bar_hwnd,
            anchor,
            *target_fullscreen,
          ) {
            anchored = true;
            break;
          }
        }

        // A still-topmost anchor that we failed to seat under must not be
        // covered by a bare HWND_TOPMOST. Leave it for the settle retry.
        // Fall back only when none of the anchors are topmost anymore.
        if !anchored
          && !anchor_still_topmost(anchor_candidates)
          && (!is_window_topmost(bar)
            || !window_is_above(bar_hwnd, *target_fullscreen))
        {
          let _ = place_bar_z_order(bar, HWND_TOPMOST);
        }
      }
    }
    DockedBarAction::RestoreNormal => {
      if is_window_topmost(bar) {
        let _ = place_bar_z_order(bar, HWND_NOTOPMOST);
      }
      let saved = take_normal_band_restore(bar_hwnd);
      if let Some(pred) = saved.predecessor {
        if predecessor_still_valid(bar_hwnd, pred) {
          let _ = place_bar_z_order(bar, HWND(pred as *mut c_void));
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use windows::{
    core::PCWSTR,
    Win32::UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, PeekMessageW,
      RegisterClassW, UnregisterClassW, HWND_TOP, PM_REMOVE, WNDCLASSW,
      WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
    },
  };

  use super::*;

  /// Serializes tests that create HWNDs, register bars, install the
  /// watcher, or touch `TEST_FOREGROUND` / `DOCKED_BARS`. Those globals
  /// are process-wide; parallel `cargo test` would otherwise race.
  ///
  /// Also holds [`WATCHER_APPLY_LOCK`] so a reconcile already in flight
  /// cannot restack a HWND this test just created. The watcher-burst
  /// test uses [`lock_native_tests_allowing_watcher`] instead: it has to
  /// pump the watcher, and that thread needs the apply lock.
  static NATIVE_TEST_LOCK: Mutex<()> = Mutex::new(());

  struct NativeTestGuard {
    _native: std::sync::MutexGuard<'static, ()>,
    _apply: std::sync::MutexGuard<'static, ()>,
  }

  fn lock_native_tests() -> NativeTestGuard {
    let native = NATIVE_TEST_LOCK
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    let apply = lock_watcher_apply();
    NativeTestGuard {
      _native: native,
      _apply: apply,
    }
  }

  fn lock_native_tests_allowing_watcher(
  ) -> std::sync::MutexGuard<'static, ()> {
    NATIVE_TEST_LOCK
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
  }

  fn clear_zorder_log() {
    test_zorder_log()
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
      .clear();
  }

  fn zorder_insert_afters(bar: isize) -> Vec<isize> {
    test_zorder_log()
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
      .iter()
      .filter(|(logged_bar, _)| *logged_bar == bar)
      .map(|(_, insert_after)| *insert_after)
      .collect()
  }

  fn obs(
    hwnd: isize,
    rect: ScreenRect,
    is_topmost: bool,
  ) -> ObservedWindow {
    ObservedWindow {
      hwnd,
      rect,
      is_topmost,
      is_visible: true,
      is_minimized: false,
      is_cloaked: false,
      is_shell_or_desktop: false,
    }
  }

  #[test]
  fn pure_policy_promotes_above_unfocused_normal_and_topmost_fullscreen_while_preserving_unrelated_topmost(
  ) {
    let mon = ScreenRect::new(0, 0, 1620, 1080);
    let bar_rect = ScreenRect::new(0, 0, 1620, 26);
    let tiled_rect = ScreenRect::new(0, 26, 810, 1080);
    let unrel_rect = ScreenRect::new(100, 0, 300, 200);

    // 1. Unfocused normal-band fullscreen + unrelated topmost: Bar
    //    promotes above fullscreen, anchored below unrelated topmost.
    let snap = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect,
      monitor_rect: mon,
      foreground_hwnd: Some(2), // tiled window
      windows_top_to_bottom: vec![
        obs(10, unrel_rect, true),
        obs(2, tiled_rect, false),
        obs(3, mon, false), // unfocused normal fullscreen game
        obs(1, bar_rect, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&snap),
      DockedBarAction::PromoteAboveUnfocusedFullscreen {
        anchor_candidates: vec![10],
        target_fullscreen: 3,
      }
    );

    // 2. Focused normal-band fullscreen: bar yields behind it.
    let snap_focused = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect,
      monitor_rect: mon,
      foreground_hwnd: Some(3),
      windows_top_to_bottom: vec![
        obs(10, unrel_rect, true),
        obs(1, bar_rect, true),
        obs(3, mon, false),
        obs(2, tiled_rect, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&snap_focused),
      DockedBarAction::YieldBehindFocusedFullscreen {
        fullscreen_hwnd: 3,
        fullscreen_is_topmost: false,
      }
    );

    // 3. Unfocused WS_EX_TOPMOST fullscreen below unrelated topmost: Bar
    //    promotes directly between unrelated topmost and topmost game.
    let snap_topmost_fs = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect,
      monitor_rect: mon,
      foreground_hwnd: Some(2),
      windows_top_to_bottom: vec![
        obs(10, unrel_rect, true),
        obs(3, mon, true), // unfocused topmost fullscreen game
        obs(2, tiled_rect, false),
        obs(1, bar_rect, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&snap_topmost_fs),
      DockedBarAction::PromoteAboveUnfocusedFullscreen {
        anchor_candidates: vec![10],
        target_fullscreen: 3,
      }
    );

    // 4. Fullscreen closed/minimized -> promoted bar restores to normal.
    let snap_no_fs = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect,
      monitor_rect: mon,
      foreground_hwnd: Some(2),
      windows_top_to_bottom: vec![
        obs(10, unrel_rect, true),
        obs(1, bar_rect, true),
        obs(2, tiled_rect, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&snap_no_fs),
      DockedBarAction::RestoreNormal
    );
  }

  #[test]
  fn pure_policy_reanchors_when_promoted_bar_overshoots_unrelated_topmost()
  {
    let mon = ScreenRect::new(0, 0, 1620, 1080);
    let bar_rect = ScreenRect::new(0, 0, 1620, 26);
    let tiled_rect = ScreenRect::new(0, 26, 810, 1080);
    let unrel_rect = ScreenRect::new(100, 0, 300, 200);

    // Partial promote: bar was moved to HWND_TOPMOST and the insert-after
    // the unrelated topmost window never landed. The bar is above the
    // unfocused fullscreen window, but it also covers `unrel`.
    let overshot = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect,
      monitor_rect: mon,
      foreground_hwnd: Some(2),
      windows_top_to_bottom: vec![
        obs(1, bar_rect, true),
        obs(10, unrel_rect, true),
        obs(3, mon, false),
        obs(2, tiled_rect, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&overshot),
      DockedBarAction::PromoteAboveUnfocusedFullscreen {
        anchor_candidates: vec![10],
        target_fullscreen: 3,
      }
    );

    // Already seated between the unrelated topmost window and the
    // unfocused fullscreen window: nothing to do, including on the
    // settle pass.
    let seated = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect,
      monitor_rect: mon,
      foreground_hwnd: Some(2),
      windows_top_to_bottom: vec![
        obs(10, unrel_rect, true),
        obs(1, bar_rect, true),
        obs(3, mon, false),
        obs(2, tiled_rect, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(compute_docked_bar_action(&seated), DockedBarAction::NoOp);

    // Topmost above the fullscreen window with no unrelated topmost
    // window above that fullscreen window.
    let no_anchor = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect,
      monitor_rect: mon,
      foreground_hwnd: Some(2),
      windows_top_to_bottom: vec![
        obs(1, bar_rect, true),
        obs(3, mon, false),
        obs(2, tiled_rect, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&no_anchor),
      DockedBarAction::NoOp
    );

    // Non-topmost bar that happens to sit above the fullscreen window
    // still has to enter the topmost band.
    let normal_above = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect,
      monitor_rect: mon,
      foreground_hwnd: Some(2),
      windows_top_to_bottom: vec![
        obs(10, unrel_rect, true),
        obs(1, bar_rect, false),
        obs(3, mon, false),
        obs(2, tiled_rect, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&normal_above),
      DockedBarAction::PromoteAboveUnfocusedFullscreen {
        anchor_candidates: vec![10],
        target_fullscreen: 3,
      }
    );
  }

  #[test]
  fn pure_policy_ignores_desktop_shell_and_cross_monitor_fullscreen() {
    let mon_a = ScreenRect::new(0, 0, 1620, 1080);
    let mon_b = ScreenRect::new(1620, 0, 3540, 1080);
    let bar_a = ScreenRect::new(0, 0, 1620, 26);

    // Desktop Progman covering mon_a is focused, while game on mon_a is
    // unfocused -> bar_a promotes above unfocused game (does not treat
    // desktop as focused fullscreen!).
    let mut desktop = obs(99, mon_a, false);
    desktop.is_shell_or_desktop = true;
    let snap_desktop_fg = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect: bar_a,
      monitor_rect: mon_a,
      foreground_hwnd: Some(99),
      windows_top_to_bottom: vec![
        obs(3, mon_a, false),
        obs(1, bar_a, false),
        desktop,
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&snap_desktop_fg),
      DockedBarAction::PromoteAboveUnfocusedFullscreen {
        anchor_candidates: vec![],
        target_fullscreen: 3,
      }
    );

    // Fullscreen game focused on monitor B does not hide bar A on monitor
    // A; unfocused fullscreen game on monitor A still lifts bar A.
    let snap_cross_mon = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect: bar_a,
      monitor_rect: mon_a,
      foreground_hwnd: Some(50), // fullscreen on mon_b
      windows_top_to_bottom: vec![
        obs(50, mon_b, false),
        obs(3, mon_a, false),
        obs(1, bar_a, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&snap_cross_mon),
      DockedBarAction::PromoteAboveUnfocusedFullscreen {
        anchor_candidates: vec![],
        target_fullscreen: 3,
      }
    );

    // Focused fullscreen on mon_b with no fullscreen on mon_a -> bar_a
    // NoOp.
    let snap_other_mon_only = DockedBarSnapshot {
      bar_hwnd: 1,
      bar_rect: bar_a,
      monitor_rect: mon_a,
      foreground_hwnd: Some(50),
      windows_top_to_bottom: vec![
        obs(50, mon_b, false),
        obs(1, bar_a, false),
      ],
      excluded_bar_hwnds: vec![1],
    };
    assert_eq!(
      compute_docked_bar_action(&snap_other_mon_only),
      DockedBarAction::NoOp
    );
  }

  unsafe extern "system" fn test_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
  ) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
  }

  struct SyntheticHwnd {
    hwnd: HWND,
    class_name: Vec<u16>,
  }

  impl SyntheticHwnd {
    fn new(
      name: &str,
      rect: ScreenRect,
      topmost: bool,
      tool: bool,
    ) -> Self {
      let class =
        format!("ZebarDockedZOrderTest-{name}-{}", uuid::Uuid::new_v4());
      let class_name: Vec<u16> =
        class.encode_utf16().chain(Some(0)).collect();
      let wc = WNDCLASSW {
        lpfnWndProc: Some(test_wnd_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
      };
      let atom = unsafe { RegisterClassW(&wc) };
      assert_ne!(atom, 0, "register class {name}");

      let title: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
      let mut ex = WS_EX_NOACTIVATE;
      if topmost {
        ex |= WS_EX_TOPMOST;
      }
      if tool {
        ex |= WS_EX_TOOLWINDOW;
      }
      let hwnd = unsafe {
        CreateWindowExW(
          ex,
          PCWSTR(class_name.as_ptr()),
          PCWSTR(title.as_ptr()),
          WS_POPUP | WS_VISIBLE,
          rect.left,
          rect.top,
          rect.width(),
          rect.height(),
          None,
          None,
          None,
          None,
        )
      }
      .expect("create synthetic window");
      Self { hwnd, class_name }
    }

    fn child_of(parent: HWND, name: &str) -> Self {
      let class =
        format!("ZebarDockedZOrderTest-{name}-{}", uuid::Uuid::new_v4());
      let class_name: Vec<u16> =
        class.encode_utf16().chain(Some(0)).collect();
      let wc = WNDCLASSW {
        lpfnWndProc: Some(test_wnd_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
      };
      let atom = unsafe { RegisterClassW(&wc) };
      assert_ne!(atom, 0, "register class {name}");

      let title: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
      let hwnd = unsafe {
        CreateWindowExW(
          WS_EX_NOACTIVATE,
          PCWSTR(class_name.as_ptr()),
          PCWSTR(title.as_ptr()),
          WS_CHILD | WS_VISIBLE,
          0,
          0,
          80,
          40,
          parent,
          None,
          None,
          None,
        )
      }
      .expect("create child window");
      Self { hwnd, class_name }
    }

    fn raw(&self) -> isize {
      self.hwnd.0 as isize
    }
  }

  impl Drop for SyntheticHwnd {
    fn drop(&mut self) {
      forget_normal_band_restore(self.raw());
      unsafe {
        let _ = DestroyWindow(self.hwnd);
        let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), None);
      }
    }
  }

  /// Visible fullscreen HWNDs already covering `probe`'s monitor.
  ///
  /// Call this before the test creates its own windows, then pass the
  /// result to [`reconcile_docked_bar_with_foreground_excluding`].
  fn ambient_fullscreen_hwnds(probe: HWND) -> Vec<isize> {
    let probe_hwnd = probe.0 as isize;
    let Some(snapshot) = snapshot_for_bar(probe_hwnd, None, &[probe_hwnd])
    else {
      return Vec::new();
    };
    snapshot
      .windows_top_to_bottom
      .iter()
      .filter(|window| {
        window.hwnd != probe_hwnd
          && is_fullscreen_covering_monitor(
            window,
            &snapshot.monitor_rect,
            &snapshot.monitor_rect,
          )
      })
      .map(|window| window.hwnd)
      .collect()
  }

  #[test]
  fn native_hwnd_bar_rises_above_unfocused_normal_and_topmost_fullscreen_and_yields_when_focused(
  ) {
    let _native = lock_native_tests();
    let probe = SyntheticHwnd::new(
      "probe",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    let ambient = ambient_fullscreen_hwnds(probe.hwnd);
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let tiled_rect = ScreenRect::new(
      mon.left,
      mon.top + 26,
      mon.left + (mon.width() / 2),
      mon.bottom,
    );
    let unrel_rect = ScreenRect::new(
      mon.left + 80,
      mon.top,
      mon.left + 280,
      mon.top + 160,
    );

    let unrel_topmost =
      SyntheticHwnd::new("unrel-top", unrel_rect, true, true);
    let bar = SyntheticHwnd::new("bar", bar_rect, false, true);
    let tiled = SyntheticHwnd::new("tiled", tiled_rect, false, true);
    let normal_fs = SyntheticHwnd::new("normal-fs", mon, false, true);

    let swp_flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;

    // Repeated transitions for a normal-band borderless fullscreen game.
    for _ in 0..3 {
      // Simulate game focused above bar.
      unsafe {
        let _ =
          SetWindowPos(normal_fs.hwnd, HWND_TOP, 0, 0, 0, 0, swp_flags);
        let _ =
          SetWindowPos(tiled.hwnd, normal_fs.hwnd, 0, 0, 0, 0, swp_flags);
        let _ = SetWindowPos(bar.hwnd, tiled.hwnd, 0, 0, 0, 0, swp_flags);
      }
      let _ = reconcile_docked_bar_with_foreground_excluding(
        bar.raw(),
        Some(normal_fs.raw()),
        &ambient,
      );
      assert!(
        window_is_above(normal_fs.raw(), bar.raw()),
        "focused normal fullscreen game must cover bar"
      );
      assert!(!is_window_topmost(bar.hwnd));

      // Focus moves away to tiled window (game remains visible &
      // unfocused).
      unsafe {
        let _ = SetWindowPos(tiled.hwnd, HWND_TOP, 0, 0, 0, 0, swp_flags);
        let _ =
          SetWindowPos(normal_fs.hwnd, tiled.hwnd, 0, 0, 0, 0, swp_flags);
      }
      let _ = reconcile_docked_bar_with_foreground_excluding(
        bar.raw(),
        Some(tiled.raw()),
        &ambient,
      );
      assert!(
        window_is_above(bar.raw(), normal_fs.raw()),
        "bar must appear above unfocused normal fullscreen game"
      );
      assert!(
        is_window_topmost(unrel_topmost.hwnd),
        "unrelated topmost window must not be demoted"
      );
      assert!(
        window_is_above(unrel_topmost.raw(), bar.raw()),
        "unrelated topmost window must stay above bar"
      );
    }

    // Focus returns to normal fullscreen game -> game covers bar again.
    let _ = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(normal_fs.raw()),
      &ambient,
    );
    assert!(window_is_above(normal_fs.raw(), bar.raw()));
    assert!(!is_window_topmost(bar.hwnd));

    // Close normal fullscreen game, test WS_EX_TOPMOST borderless
    // fullscreen.
    drop(normal_fs);
    let topmost_fs = SyntheticHwnd::new("topmost-fs", mon, true, true);
    unsafe {
      let _ = SetWindowPos(
        topmost_fs.hwnd,
        unrel_topmost.hwnd,
        0,
        0,
        0,
        0,
        swp_flags,
      );
    }

    // Topmost game focused -> game covers bar.
    let _ = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(topmost_fs.raw()),
      &ambient,
    );
    assert!(window_is_above(topmost_fs.raw(), bar.raw()));
    assert!(!is_window_topmost(bar.hwnd));

    // Focus moves away from topmost game to tiled window -> bar rises
    // between unrelated topmost and unfocused topmost game without
    // demoting either window.
    let _ = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(tiled.raw()),
      &ambient,
    );
    assert!(
      window_is_above(bar.raw(), topmost_fs.raw()),
      "bar must appear above unfocused topmost fullscreen game"
    );
    assert!(
      is_window_topmost(unrel_topmost.hwnd),
      "unrelated topmost window must remain topmost"
    );
    assert!(
      window_is_above(unrel_topmost.raw(), bar.raw()),
      "unrelated topmost window above topmost game must stay above bar"
    );
    assert!(
      is_window_topmost(topmost_fs.hwnd),
      "unfocused topmost game must not be globally demoted"
    );

    // Topmost game refocused -> game covers bar again.
    let _ = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(topmost_fs.raw()),
      &ambient,
    );
    assert!(window_is_above(topmost_fs.raw(), bar.raw()));
    assert!(!is_window_topmost(bar.hwnd));

    // Topmost game closes -> bar returns to normal (non-topmost) when no
    // fullscreen window remains on the monitor.
    let _ = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(tiled.raw()),
      &ambient,
    );
    assert!(is_window_topmost(bar.hwnd));
    drop(topmost_fs);
    let _ = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(tiled.raw()),
      &ambient,
    );
    assert!(
      !is_window_topmost(bar.hwnd),
      "bar must restore non-topmost normal z-order when no fullscreen remains"
    );
  }

  #[test]
  fn widget_registration_predicate_respects_explicit_z_order_and_dock_flag(
  ) {
    assert!(should_manage_docked_bar_z_order(true, &ZOrder::Normal));
    assert!(!should_manage_docked_bar_z_order(true, &ZOrder::TopMost));
    assert!(!should_manage_docked_bar_z_order(true, &ZOrder::BottomMost));
    assert!(!should_manage_docked_bar_z_order(false, &ZOrder::Normal));
    assert!(!should_manage_docked_bar_z_order(false, &ZOrder::TopMost));
    assert!(!should_manage_docked_bar_z_order(
      false,
      &ZOrder::BottomMost
    ));
  }

  #[test]
  fn unreconciled_normal_docked_bar_reproduces_bug_and_reconcile_recovers_without_moving_game(
  ) {
    let _native = lock_native_tests();
    let probe = SyntheticHwnd::new(
      "probe-repro",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    let ambient = ambient_fullscreen_hwnds(probe.hwnd);
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let tiled_rect = ScreenRect::new(
      mon.left,
      mon.top + 26,
      mon.left + (mon.width() / 2),
      mon.bottom,
    );

    let bar = SyntheticHwnd::new("repro-bar", bar_rect, false, true);
    let game = SyntheticHwnd::new("repro-game", mon, false, true);
    let tiled = SyntheticHwnd::new("repro-tiled", tiled_rect, false, true);
    let swp_flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;

    // Reproduce Bug 1 baseline: game was focused, then user focused tiled,
    // leaving z-order [tiled, game, bar] so unfocused game covers bar.
    unsafe {
      let _ = SetWindowPos(tiled.hwnd, HWND_TOP, 0, 0, 0, 0, swp_flags);
      let _ = SetWindowPos(game.hwnd, tiled.hwnd, 0, 0, 0, 0, swp_flags);
      let _ = SetWindowPos(bar.hwnd, game.hwnd, 0, 0, 0, 0, swp_flags);
    }
    assert!(
      window_is_above(game.raw(), bar.raw()),
      "baseline must reproduce Bug 1 (unfocused fullscreen covers docked bar)"
    );

    // Apply Zebar's reconciliation with tiled owning foreground.
    let action = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(tiled.raw()),
      &ambient,
    );
    assert!(matches!(
      action,
      DockedBarAction::PromoteAboveUnfocusedFullscreen { .. }
    ));
    assert!(
      window_is_above(bar.raw(), game.raw()),
      "docked bar must sit above unfocused fullscreen game after reconcile"
    );
    // Game must remain visible, unminimized, and at its full monitor rect.
    assert!(unsafe { IsWindowVisible(game.hwnd) }.as_bool());
    assert!(!unsafe { IsIconic(game.hwnd) }.as_bool());
    assert_eq!(visible_window_rect(game.hwnd), Some(mon));
    assert_eq!(visible_window_rect(bar.hwnd), Some(bar_rect));
  }

  #[test]
  fn native_hwnd_same_monitor_overlap_non_fullscreen_does_not_promote_bar_but_near_fullscreen_does(
  ) {
    let _native = lock_native_tests();
    let probe = SyntheticHwnd::new(
      "probe-overlap",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    let ambient = ambient_fullscreen_hwnds(probe.hwnd);
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let work_rect =
      ScreenRect::new(mon.left, mon.top + 26, mon.right, mon.bottom);
    let small_overlap = ScreenRect::new(
      mon.left + 100,
      mon.top,
      mon.left + 600,
      mon.top + 400,
    );
    let near_fs_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.bottom - 1);

    let bar = SyntheticHwnd::new("bar-overlap", bar_rect, false, true);
    let maximized_like =
      SyntheticHwnd::new("max-work", work_rect, false, true);
    let floating_overlap =
      SyntheticHwnd::new("float-overlap", small_overlap, false, true);

    // Maximized window in working area + smaller floating window
    // overlapping the top strip must NOT promote a zOrder:normal
    // docked bar to topmost.
    let action = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(maximized_like.raw()),
      &ambient,
    );
    assert_eq!(action, DockedBarAction::NoOp);
    assert!(!is_window_topmost(bar.hwnd));
    drop(floating_overlap);

    // Borderless game sized W x (H-1) overlapping the bar DOES qualify as
    // fullscreen covering the monitor.
    let near_fs = SyntheticHwnd::new("near-fs", near_fs_rect, false, true);
    let swp_flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
      let _ = SetWindowPos(near_fs.hwnd, HWND_TOP, 0, 0, 0, 0, swp_flags);
      let _ = SetWindowPos(bar.hwnd, near_fs.hwnd, 0, 0, 0, 0, swp_flags);
    }
    let action = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(maximized_like.raw()),
      &ambient,
    );
    assert!(matches!(
      action,
      DockedBarAction::PromoteAboveUnfocusedFullscreen { .. }
    ));
    assert!(window_is_above(bar.raw(), near_fs.raw()));
  }

  #[test]
  fn native_hwnd_subclass_handles_abn_fullscreen_and_cleans_up_on_destroy()
  {
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    let _native = lock_native_tests();
    let bar = SyntheticHwnd::new(
      "subclass-bar",
      ScreenRect::new(0, 0, 400, 26),
      false,
      true,
    );
    let raw = bar.raw();
    register_docked_bar(raw);
    install_docked_bar_subclass(raw);

    assert!(
      docked_bars().lock().expect("lock").contains(&raw),
      "bar should be registered"
    );

    // Send ABN_FULLSCREENAPP notifications directly to the subclassed
    // HWND.
    unsafe {
      let _ = SendMessageW(
        bar.hwnd,
        APPBAR_CALLBACK_MESSAGE,
        WPARAM(ABN_FULLSCREENAPP as usize),
        LPARAM(1),
      );
      let _ = SendMessageW(
        bar.hwnd,
        APPBAR_CALLBACK_MESSAGE,
        WPARAM(ABN_FULLSCREENAPP as usize),
        LPARAM(0),
      );
    }

    // Destroying the window triggers WM_NCDESTROY which removes the
    // subclass and unregisters the bar.
    drop(bar);
    assert!(
      !docked_bars().lock().expect("lock").contains(&raw),
      "WM_NCDESTROY must unregister the docked bar"
    );
  }

  fn pump_until(deadline: Instant, done: &mpsc::Receiver<()>) -> bool {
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
      if done.try_recv().is_ok() {
        return true;
      }
      thread::sleep(Duration::from_millis(5));
    }
    false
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
      thread::sleep(Duration::from_millis(5));
    }
  }

  /// Applies `action` from a thread that does not own `bar`, while this
  /// thread pumps the owner's queue so synchronous `SetWindowPos` can
  /// complete.
  fn apply_from_other_thread(bar: isize, action: DockedBarAction) {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
      apply_docked_bar_action(bar, &action);
      let _ = tx.send(());
    });
    assert!(
      pump_until(Instant::now() + Duration::from_secs(2), &rx),
      "cross-thread apply did not finish"
    );
    pump_ms(50);
  }

  fn place_after(hwnd: HWND, insert_after: HWND) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    let _ = unsafe { SetWindowPos(hwnd, insert_after, 0, 0, 0, 0, flags) };
  }

  #[test]
  fn reconcile_repairs_topmost_bar_that_covers_unrelated_topmost() {
    let _native = lock_native_tests();
    let probe = SyntheticHwnd::new(
      "probe-overshoot",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    let ambient = ambient_fullscreen_hwnds(probe.hwnd);
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let tiled_rect = ScreenRect::new(
      mon.left,
      mon.top + 26,
      mon.left + (mon.width() / 2),
      mon.bottom,
    );
    let unrel_rect = ScreenRect::new(
      mon.left + 80,
      mon.top,
      mon.left + 280,
      mon.top + 160,
    );

    let unrel = SyntheticHwnd::new("unrel-over", unrel_rect, true, true);
    let bar = SyntheticHwnd::new("bar-over", bar_rect, false, true);
    let tiled = SyntheticHwnd::new("tiled-over", tiled_rect, false, true);
    let game = SyntheticHwnd::new("game-over", mon, false, true);

    // HWND_TOPMOST alone, which is what a cross-thread promote used to
    // leave behind when the insert-after was dropped or unverified.
    // Seat `unrel` directly under that topmost bar so the overshoot is
    // unambiguous even if other topmost windows exist.
    let swp_flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
      let _ = SetWindowPos(bar.hwnd, HWND_TOPMOST, 0, 0, 0, 0, swp_flags);
      let _ = SetWindowPos(unrel.hwnd, bar.hwnd, 0, 0, 0, 0, swp_flags);
    }
    assert!(
      is_window_topmost(unrel.hwnd),
      "setup must keep the unrelated window topmost"
    );
    assert!(
      window_is_above(bar.raw(), unrel.raw()),
      "setup must place the bar above the unrelated topmost window"
    );

    let action = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(tiled.raw()),
      &ambient,
    );
    assert!(
      matches!(
        action,
        DockedBarAction::PromoteAboveUnfocusedFullscreen { .. }
      ),
      "settle/reconcile must re-anchor an overshot bar, got {action:?}"
    );
    assert!(
      window_is_above(unrel.raw(), bar.raw()),
      "unrelated topmost window must be restored above the bar"
    );
    assert!(
      window_is_above(bar.raw(), game.raw()),
      "bar must stay above the unfocused fullscreen window"
    );
    assert!(is_window_topmost(unrel.hwnd));
    assert!(is_window_topmost(bar.hwnd));
    assert!(!is_window_topmost(game.hwnd));
  }

  #[test]
  fn cross_thread_apply_promotes_below_unrelated_topmost_and_yields_behind_focused_game(
  ) {
    let _native = lock_native_tests();
    let probe = SyntheticHwnd::new(
      "probe-xthread",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let unrel_rect = ScreenRect::new(
      mon.left + 80,
      mon.top,
      mon.left + 280,
      mon.top + 160,
    );

    let unrel = SyntheticHwnd::new("unrel-x", unrel_rect, true, true);
    let bar = SyntheticHwnd::new("bar-x", bar_rect, false, true);
    let game = SyntheticHwnd::new("game-x", mon, false, true);
    install_docked_bar_subclass(bar.raw());

    // Repeated focus transitions, applied from a thread that does not
    // own the bar (the production watcher path).
    for _ in 0..2 {
      let _ = unsafe {
        SetWindowPos(
          bar.hwnd,
          HWND_NOTOPMOST,
          0,
          0,
          0,
          0,
          SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
      };
      place_after(game.hwnd, HWND_TOP);
      place_after(bar.hwnd, game.hwnd);
      assert!(
        !is_window_topmost(bar.hwnd),
        "setup bar must be non-topmost"
      );
      assert!(
        window_is_above(game.raw(), bar.raw()),
        "setup fullscreen window must cover the bar"
      );

      apply_from_other_thread(
        bar.raw(),
        DockedBarAction::PromoteAboveUnfocusedFullscreen {
          anchor_candidates: vec![unrel.raw()],
          target_fullscreen: game.raw(),
        },
      );
      assert!(
        is_window_topmost(bar.hwnd),
        "cross-thread promote must put the bar in the topmost band"
      );
      assert!(
        window_is_above(bar.raw(), game.raw()),
        "cross-thread promote must place the bar above the fullscreen window"
      );
      assert!(
        window_is_above(unrel.raw(), bar.raw()),
        "cross-thread promote must keep the unrelated topmost window above the bar"
      );
      assert!(is_window_topmost(unrel.hwnd));
      assert!(!is_window_topmost(game.hwnd));

      // Bar is topmost. Yielding behind a normal-band fullscreen window
      // has to clear WS_EX_TOPMOST; insert-after alone does not.
      apply_from_other_thread(
        bar.raw(),
        DockedBarAction::YieldBehindFocusedFullscreen {
          fullscreen_hwnd: game.raw(),
          fullscreen_is_topmost: false,
        },
      );
      assert!(
        !is_window_topmost(bar.hwnd),
        "cross-thread yield must clear WS_EX_TOPMOST"
      );
      assert!(
        window_is_above(game.raw(), bar.raw()),
        "cross-thread yield must place the focused fullscreen window above the bar"
      );
      assert!(
        is_window_topmost(unrel.hwnd),
        "cross-thread yield must not demote the unrelated topmost window"
      );
    }

    // WS_EX_TOPMOST fullscreen window: promote between unrel and the
    // game, then yield with HWND_NOTOPMOST.
    drop(game);
    let top_game = SyntheticHwnd::new("game-x-top", mon, true, true);
    place_after(top_game.hwnd, unrel.hwnd);
    assert!(window_is_above(unrel.raw(), top_game.raw()));
    assert!(!is_window_topmost(bar.hwnd));

    apply_from_other_thread(
      bar.raw(),
      DockedBarAction::PromoteAboveUnfocusedFullscreen {
        anchor_candidates: vec![unrel.raw()],
        target_fullscreen: top_game.raw(),
      },
    );
    assert!(is_window_topmost(bar.hwnd));
    assert!(window_is_above(bar.raw(), top_game.raw()));
    assert!(window_is_above(unrel.raw(), bar.raw()));
    assert!(is_window_topmost(top_game.hwnd));
    assert!(is_window_topmost(unrel.hwnd));

    apply_from_other_thread(
      bar.raw(),
      DockedBarAction::YieldBehindFocusedFullscreen {
        fullscreen_hwnd: top_game.raw(),
        fullscreen_is_topmost: true,
      },
    );
    assert!(!is_window_topmost(bar.hwnd));
    assert!(window_is_above(top_game.raw(), bar.raw()));
    assert!(is_window_topmost(unrel.hwnd));
    assert!(is_window_topmost(top_game.hwnd));
  }

  #[test]
  fn settle_burst_spans_the_first_focus_of_a_new_fullscreen_window() {
    let mut burst = SettleBurst::default();
    // Show/location is debounced and runs before SetForegroundWindow.
    burst = burst.on_debounced(true, false);
    assert_eq!(burst.remaining, SettleBurst::NEW_FULLSCREEN_TICKS);
    // The repro pumps 120ms (~4 ticks) before focusing the new popup.
    for _ in 0..4 {
      burst = burst.on_tick(false);
    }
    assert!(
      burst.pending(),
      "burst must still be running when the first focus lands"
    );
    let left = burst.remaining;
    for _ in 0..left {
      burst = burst.on_tick(false);
    }
    assert!(!burst.pending());

    // A later focus of an already-known window keeps the one-shot settle.
    burst = burst.on_immediate(false, false);
    assert_eq!(burst.remaining, 1);
    burst = burst.on_tick(false);
    assert!(!burst.pending());

    // Quiet location changes must not keep the watcher awake.
    burst = burst.on_debounced(false, false);
    assert!(!burst.pending());

    // An apply that did not stick is retried from the event, then ticks
    // count down without refilling.
    burst = burst.on_immediate(false, true);
    assert!(burst.remaining >= SettleBurst::UNRESOLVED_TICKS);
    let before = burst.remaining;
    burst = burst.on_tick(false);
    assert_eq!(burst.remaining, before - 1);
  }

  #[test]
  fn watcher_burst_yields_when_new_fullscreen_becomes_focused_without_another_event(
  ) {
    let _native = lock_native_tests_allowing_watcher();
    let probe = SyntheticHwnd::new(
      "probe-burst",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let peer_rect = ScreenRect::new(
      mon.left,
      mon.top + 26,
      mon.left + mon.width() / 2,
      mon.bottom,
    );
    let unrel_rect = ScreenRect::new(
      mon.left + 80,
      mon.top,
      mon.left + 280,
      mon.top + 160,
    );

    let unrel = SyntheticHwnd::new("unrel-burst", unrel_rect, true, true);
    let bar = SyntheticHwnd::new("bar-burst", bar_rect, false, true);
    let peer = SyntheticHwnd::new("peer-burst", peer_rect, false, true);
    let moonlight = SyntheticHwnd::new("moon-burst", mon, false, true);
    let fg = force_test_foreground(Some(peer.raw()));
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
      let _ = SetWindowPos(bar.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
    }
    let _unregister = UnregisterOnDrop(bar.raw());
    register_docked_bar(bar.raw());
    install_docked_bar_subclass(bar.raw());

    pump_ms(150);
    let _ = pump_until_pred(1000, || test_burst_remaining() > 0);
    assert!(
      pump_until_pred(3000, || test_burst_remaining() == 0),
      "startup settle burst should finish before the new fullscreen window"
    );
    assert!(
      is_window_topmost(bar.hwnd),
      "bar must stay topmost above the pre-existing unfocused fullscreen window"
    );
    assert!(
      window_is_above(bar.raw(), moonlight.raw()),
      "bar must be above the pre-existing unfocused fullscreen window"
    );
    assert!(is_window_topmost(unrel.hwnd));
    assert!(
      window_is_above(unrel.raw(), bar.raw()),
      "unrelated topmost window must stay above the bar"
    );

    let game = SyntheticHwnd::new("game-burst", mon, false, true);
    // Creation's show/location reconcile, delivered before focus.
    request_reconcile(WM_RECONCILE_DEBOUNCED);
    assert!(
      pump_until_pred(1000, || test_burst_remaining() > 0),
      "a newly created fullscreen window must arm a settle burst"
    );
    assert!(
      is_window_topmost(bar.hwnd),
      "burst must leave the bar topmost while the new fullscreen window is unfocused"
    );

    // First focus arrives with no further win-event. Cycle 2a on the live
    // desktop delivered that event; cycle 1a did not.
    drop(fg);
    let _fg = force_test_foreground(Some(game.raw()));
    assert!(
      pump_until_pred(1500, || {
        !is_window_topmost(bar.hwnd) && window_is_above(game.raw(), bar.raw())
      }),
      "settle burst must yield the topmost bar behind the newly focused fullscreen window"
    );
    assert!(
      is_window_topmost(unrel.hwnd),
      "yield must not demote the unrelated topmost window"
    );
    assert!(
      window_is_above(unrel.raw(), bar.raw()),
      "unrelated topmost window must stay above the bar after yield"
    );
  }

  struct UnregisterOnDrop(isize);

  impl Drop for UnregisterOnDrop {
    fn drop(&mut self) {
      unregister_docked_bar(self.0);
    }
  }

  fn pump_until_pred(ms: u64, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
      if pred() {
        return true;
      }
      pump_ms(20);
    }
    pred()
  }

  #[test]
  fn anchored_promote_does_not_call_hwnd_topmost_while_anchor_is_topmost()
  {
    let _native = lock_native_tests();
    let probe = SyntheticHwnd::new(
      "probe-anchor",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let unrel_rect = ScreenRect::new(
      mon.left + 80,
      mon.top,
      mon.left + 280,
      mon.top + 160,
    );

    let unrel = SyntheticHwnd::new("unrel-anchor", unrel_rect, true, true);
    let bar = SyntheticHwnd::new("bar-anchor", bar_rect, false, true);
    let game = SyntheticHwnd::new("game-anchor", mon, false, true);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
      let _ = SetWindowPos(game.hwnd, HWND_TOP, 0, 0, 0, 0, flags);
      let _ = SetWindowPos(bar.hwnd, game.hwnd, 0, 0, 0, 0, flags);
      let _ = SetWindowPos(unrel.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
    }
    assert!(
      is_window_topmost(unrel.hwnd),
      "setup anchor must be topmost"
    );
    assert!(
      window_is_above(unrel.raw(), game.raw()),
      "setup must keep the topmost anchor above the fullscreen window"
    );
    assert!(
      window_is_above(game.raw(), bar.raw()),
      "setup must keep the fullscreen window above the bar"
    );
    assert!(!is_window_topmost(bar.hwnd));

    clear_zorder_log();
    // Production apply runs on the watcher thread, not the window owner.
    apply_from_other_thread(
      bar.raw(),
      DockedBarAction::PromoteAboveUnfocusedFullscreen {
        anchor_candidates: vec![unrel.raw()],
        target_fullscreen: game.raw(),
      },
    );

    let inserts = zorder_insert_afters(bar.raw());
    let bare_topmost = HWND_TOPMOST.0 as isize;
    assert!(
      inserts.contains(&unrel.raw()),
      "anchored promote must insert after the topmost anchor, inserts={inserts:?}"
    );
    for (index, insert_after) in inserts.iter().enumerate() {
      if *insert_after == bare_topmost {
        assert_eq!(
          inserts.get(index + 1),
          Some(&unrel.raw()),
          "HWND_TOPMOST must be paired with insert-after the anchor before apply returns: {inserts:?}"
        );
      }
    }
    assert!(
      is_window_topmost(bar.hwnd),
      "anchored promote must leave the bar topmost, inserts={inserts:?}"
    );
    assert!(
      window_is_above(bar.raw(), game.raw()),
      "bar must sit above the unfocused fullscreen window"
    );
    assert!(
      window_is_above(unrel.raw(), bar.raw()),
      "bar must stay below the unrelated topmost anchor"
    );
    assert!(is_window_topmost(unrel.hwnd));
  }

  #[test]
  fn child_foreground_resolves_to_fullscreen_root_and_bar_yields() {
    let _native = lock_native_tests();
    let probe = SyntheticHwnd::new(
      "probe-child",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    let ambient = ambient_fullscreen_hwnds(probe.hwnd);
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let fullscreen = SyntheticHwnd::new("fs-root", mon, false, true);
    let child = SyntheticHwnd::child_of(fullscreen.hwnd, "fs-child");
    let bar = SyntheticHwnd::new("bar-child", bar_rect, true, true);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
      let _ =
        SetWindowPos(fullscreen.hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
      let _ = SetWindowPos(bar.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
    }
    assert_eq!(
      root_foreground_hwnd(child.raw()),
      fullscreen.raw(),
      "GA_ROOT of a child foreground HWND must be the top-level fullscreen window"
    );
    assert!(
      is_window_topmost(bar.hwnd),
      "setup bar must be topmost so a missed fullscreen match cannot hide as NoOp"
    );

    let action = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(child.raw()),
      &ambient,
    );
    assert!(
      matches!(
        action,
        DockedBarAction::YieldBehindFocusedFullscreen {
          fullscreen_hwnd,
          ..
        } if fullscreen_hwnd == fullscreen.raw()
      ),
      "child foreground must yield behind the fullscreen root, got {action:?}"
    );
    assert!(
      window_is_above(fullscreen.raw(), bar.raw()),
      "focused fullscreen root must cover the bar"
    );
    assert!(!is_window_topmost(bar.hwnd));
  }

  #[test]
  fn normal_band_predecessor_restored_after_topmost_fullscreen_yield() {
    let _native = lock_native_tests();
    let probe = SyntheticHwnd::new(
      "probe-pred",
      ScreenRect::new(0, 0, 100, 100),
      false,
      true,
    );
    let mon = monitor_rect_for_window(probe.hwnd).expect("monitor rect");
    let ambient = ambient_fullscreen_hwnds(probe.hwnd);
    drop(probe);

    let bar_rect =
      ScreenRect::new(mon.left, mon.top, mon.right, mon.top + 26);
    let widget_rect = ScreenRect::new(
      mon.left + 40,
      mon.top,
      mon.left + 360,
      mon.top + 180,
    );
    let tiled_rect = ScreenRect::new(
      mon.left,
      mon.top + 200,
      mon.left + mon.width() / 2,
      mon.bottom,
    );

    let widget =
      SyntheticHwnd::new("float-widget", widget_rect, false, true);
    let bar = SyntheticHwnd::new("bar-pred", bar_rect, false, true);
    let tiled = SyntheticHwnd::new("tiled-pred", tiled_rect, false, true);
    let game = SyntheticHwnd::new("game-pred", mon, true, true);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
      let _ = SetWindowPos(widget.hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
      let _ = SetWindowPos(bar.hwnd, widget.hwnd, 0, 0, 0, 0, flags);
      let _ = SetWindowPos(tiled.hwnd, bar.hwnd, 0, 0, 0, 0, flags);
    }
    assert!(
      window_is_above(game.raw(), widget.raw()),
      "topmost fullscreen window must start above the floating widget"
    );
    assert!(
      window_is_above(widget.raw(), bar.raw()),
      "floating widget must start above the bar"
    );
    assert_eq!(
      find_normal_band_predecessor(bar.raw()),
      Some(widget.raw()),
      "the window immediately above the bar must be the floating widget"
    );

    let promoted = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(tiled.raw()),
      &ambient,
    );
    assert!(
      matches!(
        promoted,
        DockedBarAction::PromoteAboveUnfocusedFullscreen { .. }
      ),
      "unfocused topmost fullscreen window must promote the bar, got {promoted:?}"
    );
    assert!(is_window_topmost(bar.hwnd));
    assert!(window_is_above(bar.raw(), game.raw()));
    assert!(
      normal_band_restore_pending(bar.raw()),
      "first promotion must remember that the normal band needs a restore"
    );
    assert_eq!(
      normal_band_restore_map()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(&bar.raw())
        .and_then(|state| state.predecessor),
      Some(widget.raw())
    );

    let yielded = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(game.raw()),
      &ambient,
    );
    assert!(
      matches!(
        yielded,
        DockedBarAction::YieldBehindFocusedFullscreen {
          fullscreen_is_topmost: true,
          ..
        }
      ),
      "focusing the topmost fullscreen window must yield, got {yielded:?}"
    );
    assert!(!is_window_topmost(bar.hwnd));
    assert!(window_is_above(game.raw(), bar.raw()));
    assert!(
      window_is_above(bar.raw(), widget.raw()),
      "HWND_NOTOPMOST leaves the bar at the top of the normal band, above the widget"
    );
    assert!(
      normal_band_restore_pending(bar.raw()),
      "yielding to a topmost fullscreen window must keep the saved predecessor"
    );

    drop(game);
    let restored = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(tiled.raw()),
      &ambient,
    );
    assert_eq!(
      restored,
      DockedBarAction::RestoreNormal,
      "closing the fullscreen window must restore the normal band even though the bar is no longer topmost"
    );
    assert!(!is_window_topmost(bar.hwnd));
    assert!(
      window_is_above(widget.raw(), bar.raw()),
      "bar must return below the floating widget that was above it before promotion"
    );
    assert!(
      !normal_band_restore_pending(bar.raw()),
      "the saved predecessor is consumed by that one restore"
    );

    let again = reconcile_docked_bar_with_foreground_excluding(
      bar.raw(),
      Some(tiled.raw()),
      &ambient,
    );
    assert_eq!(again, DockedBarAction::NoOp);
    assert!(window_is_above(widget.raw(), bar.raw()));
  }
}
