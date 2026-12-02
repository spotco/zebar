//! Synthetic borderless fullscreen / docked-bar z-order reproducer and
//! interactive debugger for Windows.
//!
//! Usage:
//!   cargo run -p zebar --example repro_fullscreen_bar_zorder --
//! --self-contained   cargo run -p zebar --example
//! repro_fullscreen_bar_zorder -- --live   cargo run -p zebar --example
//! repro_fullscreen_bar_zorder -- --live --topmost-game --hold-seconds 15
//!
//! Modes:
//! - `--live` (default): discovers a running Zebar bar HWND (title prefix
//!   `"Zebar - "`), spawns synthetic borderless fullscreen game HWNDs
//!   (normal and `WS_EX_TOPMOST`) plus a working-area peer and an
//!   unrelated topmost window, drives focus transitions, and verifies
//!   native z-order + focus.
//! - `--self-contained`: spawns its own synthetic docked bar HWND as well
//!   so the reproducer can run without a live Zebar process (for baseline
//!   reproduction and automated checks).

#[cfg(not(target_os = "windows"))]
fn main() {
  eprintln!("repro_fullscreen_bar_zorder is Windows-only.");
}

#[cfg(target_os = "windows")]
fn main() {
  win_repro::run();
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
      Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO,
        MONITOR_DEFAULTTONEAREST,
      },
      UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClassNameW, GetForegroundWindow, GetTopWindow, GetWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowTextW, IsWindowVisible,
        PeekMessageW, RegisterClassW, SetForegroundWindow, SetWindowPos,
        TranslateMessage, UnregisterClassW, GWL_EXSTYLE, GW_HWNDNEXT,
        HWND_TOP, MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
      },
    },
  };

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

  fn find_live_zebar_bar() -> Option<HWND> {
    let mut cur = unsafe { GetTopWindow(None) }.ok()?;
    while !cur.0.is_null() {
      if unsafe { IsWindowVisible(cur) }.as_bool() {
        let title = window_text(cur);
        if title.starts_with("Zebar - ") {
          return Some(cur);
        }
      }
      cur = match unsafe { GetWindow(cur, GW_HWNDNEXT) } {
        Ok(next) => next,
        Err(_) => break,
      };
    }
    None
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

  fn report(
    step: &str,
    bar: HWND,
    game: &SynthWindow,
    peer: &SynthWindow,
    unrel: &SynthWindow,
  ) {
    let fg = unsafe { GetForegroundWindow() };
    let rb = rank_of(bar);
    let rg = rank_of(game.hwnd);
    let rp = rank_of(peer.hwnd);
    let ru = rank_of(unrel.hwnd);
    let bar_above_game = matches!((rb, rg), (Some(b), Some(g)) if b < g);
    println!(
      "{step:<44} | fg=0x{:X} | bar@{rb:?}(top={}) {}@{rg:?}(top={}) {}@{rp:?}(top={}) unrel@{ru:?}(top={}) | barAboveGame={bar_above_game}",
      fg.0 as usize,
      u8::from(is_topmost(bar)),
      game.label,
      u8::from(is_topmost(game.hwnd)),
      peer.label,
      u8::from(is_topmost(peer.hwnd)),
      u8::from(is_topmost(unrel.hwnd)),
    );
  }

  pub fn run() {
    let args: Vec<String> = env::args().collect();
    let self_contained = args.iter().any(|a| a == "--self-contained");
    let hold_seconds: u64 = args
      .windows(2)
      .find(|w| w[0] == "--hold-seconds")
      .and_then(|w| w[1].parse().ok())
      .unwrap_or(0);
    let explicit_bar_hwnd: Option<HWND> = args
      .windows(2)
      .find(|w| w[0] == "--bar-hwnd")
      .and_then(|w| {
        let raw = w[1].trim_start_matches("0x").trim_start_matches("0X");
        usize::from_str_radix(raw, 16).ok()
      })
      .map(|v| HWND(v as *mut c_void));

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

    let synth_bar = if self_contained {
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

    let bar_hwnd = explicit_bar_hwnd
      .or_else(|| synth_bar.as_ref().map(|w| w.hwnd))
      .or_else(find_live_zebar_bar)
      .expect(
        "No live Zebar window found (pass --self-contained or --bar-hwnd 0x...)",
      );

    let mut bar_rect = RECT::default();
    let _ = unsafe { GetWindowRect(bar_hwnd, &mut bar_rect) };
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
      "Target bar: 0x{:X} cls='{}' title='{}' rect=({},{})-({},{}) top={} rank={:?}",
      bar_hwnd.0 as usize,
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
      pump_ms(120);

      for cycle in 1..=2 {
        unsafe {
          let _ = SetForegroundWindow(game.hwnd);
        }
        pump_ms(200);
        report(
          &format!("cycle {cycle}a: game focused"),
          bar_hwnd,
          &game,
          &peer,
          &unrel,
        );

        unsafe {
          let _ = SetForegroundWindow(peer.hwnd);
        }
        pump_ms(200);
        report(
          &format!("cycle {cycle}b: peer focused (game unfocused)"),
          bar_hwnd,
          &game,
          &peer,
          &unrel,
        );
      }

      if hold_seconds > 0 {
        println!("Holding {label} open for {hold_seconds}s for visual/manual inspection...");
        pump_ms(hold_seconds * 1000);
      }

      // Leave peer focused, drop game, inspect bar return to normal.
      drop(game);
      pump_ms(200);
      println!(
        "after closing {label}: bar top={} rank={:?} unrel top={}",
        u8::from(is_topmost(bar_hwnd)),
        rank_of(bar_hwnd),
        u8::from(is_topmost(unrel.hwnd)),
      );
    }

    // Ensure clean SWP_NOACTIVATE sanity on self-contained bar before
    // exit.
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
  }
}
