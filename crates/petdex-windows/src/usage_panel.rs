use crate::usage_store::{self, App, Counts, Snapshot};
use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver};
use std::thread;

type Handle = *mut c_void;
type Hwnd = Handle;
type Hdc = Handle;
type Font = Handle;

const CLASS_NAME: &str = "PetdexUsagePanel";
const WIDTH: i32 = 464;
const HEIGHT: i32 = 600;
const REFRESH_TIMER: usize = 1;
const REFRESH_INTERVAL_MS: u32 = 30_000;
const QUERY_DONE: u32 = 0x8000 + 14;
const REFRESH: usize = 101;
const CLOSE: usize = 102;
const RANGE_START: usize = 110;
const APP_START: usize = 120;
const MODEL_LIST: usize = 140;
const DAY_OPTIONS: [(u32, &str); 3] = [(1, "今天"), (7, "近 7 天"), (30, "近 30 天")];
const ACCENTS: [u32; 4] = [
    rgb(163, 197, 255),
    rgb(194, 177, 255),
    rgb(134, 224, 207),
    rgb(240, 180, 231),
];

const BACKGROUND: u32 = rgb(18, 26, 46);
const HERO: u32 = rgb(35, 49, 88);
const CARD: u32 = rgb(28, 42, 67);
const LIST_BG: u32 = rgb(23, 37, 61);
const SELECTED: u32 = rgb(44, 65, 90);
const INK: u32 = rgb(246, 249, 255);
const MUTED: u32 = rgb(176, 192, 221);
const DIVIDER: u32 = rgb(51, 68, 99);

const WM_DESTROY: u32 = 0x0002;
const WM_PAINT: u32 = 0x000F;
const WM_CLOSE: u32 = 0x0010;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_DRAWITEM: u32 = 0x002B;
const WM_KEYDOWN: u32 = 0x0100;
const WM_COMMAND: u32 = 0x0111;
const WM_TIMER: u32 = 0x0113;
const WM_CTLCOLORLISTBOX: u32 = 0x0134;
const LB_ADDSTRING: u32 = 0x0180;
const LB_RESETCONTENT: u32 = 0x0184;
const LB_SETCURSEL: u32 = 0x0186;
const LB_GETCURSEL: u32 = 0x0188;
const LB_GETTOPINDEX: u32 = 0x018E;
const LB_SETTOPINDEX: u32 = 0x0197;
const LB_SETITEMHEIGHT: u32 = 0x01A0;
const WS_CHILD_VISIBLE_TABSTOP: u32 = 0x4000_0000 | 0x1000_0000 | 0x0001_0000;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}

#[repr(C)]
struct WndClass {
    size: u32,
    style: u32,
    proc: unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize,
    cls_extra: i32,
    wnd_extra: i32,
    instance: Handle,
    icon: Handle,
    cursor: Handle,
    background: Handle,
    menu_name: *const u16,
    name: *const u16,
    small_icon: Handle,
}

#[repr(C)]
struct PaintStruct {
    dc: Hdc,
    erase: i32,
    rect: Rect,
    restore: i32,
    inc_update: i32,
    reserved: [u8; 32],
}

#[repr(C)]
struct DrawItem {
    control_type: u32,
    control_id: u32,
    item_id: u32,
    action: u32,
    state: u32,
    hwnd: Hwnd,
    dc: Hdc,
    rect: Rect,
    data: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn GetLastError() -> u32;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassExW(class: *const WndClass) -> u16;
    fn CreateWindowExW(
        ex: u32,
        class: *const u16,
        text: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        owner: Hwnd,
        menu: Handle,
        instance: Handle,
        param: Handle,
    ) -> Hwnd;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn DefWindowProcW(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> isize;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    fn SetWindowRgn(hwnd: Hwnd, region: Handle, redraw: i32) -> i32;
    fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn MonitorFromWindow(hwnd: Hwnd, flags: u32) -> Handle;
    fn GetMonitorInfoW(monitor: Handle, info: *mut MonitorInfo) -> i32;
    fn SetTimer(hwnd: Hwnd, id: usize, interval: u32, callback: *const c_void) -> usize;
    fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
    fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: i32) -> i32;
    fn LoadCursorW(instance: Handle, name: *const u16) -> Handle;
    fn IsDialogMessageW(hwnd: Hwnd, message: *mut c_void) -> i32;
    fn SendMessageW(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> isize;
    fn PostMessageW(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> i32;
    fn BeginPaint(hwnd: Hwnd, paint: *mut PaintStruct) -> Hdc;
    fn EndPaint(hwnd: Hwnd, paint: *const PaintStruct) -> i32;
    fn FillRect(dc: Hdc, rect: *const Rect, brush: Handle) -> i32;
    fn DrawTextW(dc: Hdc, text: *const u16, len: i32, rect: *mut Rect, format: u32) -> i32;
    fn DrawFocusRect(dc: Hdc, rect: *const Rect) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn SetBkMode(dc: Hdc, mode: i32) -> i32;
    fn SetTextColor(dc: Hdc, color: u32) -> u32;
    fn CreateSolidBrush(color: u32) -> Handle;
    fn CreatePen(style: i32, width: i32, color: u32) -> Handle;
    fn GetStockObject(index: i32) -> Handle;
    fn SelectObject(dc: Hdc, object: Handle) -> Handle;
    fn DeleteObject(object: Handle) -> i32;
    fn RoundRect(dc: Hdc, l: i32, t: i32, r: i32, b: i32, width: i32, height: i32) -> i32;
    fn CreateRoundRectRgn(l: i32, t: i32, r: i32, b: i32, width: i32, height: i32) -> Handle;
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strikeout: u32,
        character_set: u32,
        output: u32,
        clip: u32,
        quality: u32,
        pitch: u32,
        family: *const u16,
    ) -> Font;
}

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

const fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn location(pet: Rect, work: Rect) -> (i32, i32) {
    let left = work.left + 8;
    let top = work.top + 8;
    let right = (work.right - WIDTH - 8).max(left);
    let bottom = (work.bottom - HEIGHT - 8).max(top);
    let x = (pet.left + (pet.right - pet.left - WIDTH) / 2).clamp(left, right);
    let above = pet.top - HEIGHT - 12;
    let below = pet.bottom + 12;

    if above >= top {
        (x, above.min(bottom))
    } else if below <= bottom {
        (x, below)
    } else if pet.left - WIDTH - 12 >= left {
        (pet.left - WIDTH - 12, pet.top.clamp(top, bottom))
    } else if pet.right + 12 <= right {
        (pet.right + 12, pet.top.clamp(top, bottom))
    } else {
        (x, above.clamp(top, bottom))
    }
}

unsafe fn screen_position(owner: Hwnd) -> (i32, i32) {
    let mut pet = Rect::default();
    let mut info: MonitorInfo = zeroed();
    info.size = size_of::<MonitorInfo>() as u32;
    if GetWindowRect(owner, &mut pet) == 0
        || GetMonitorInfoW(MonitorFromWindow(owner, 2), &mut info) == 0
    {
        return (16, 16);
    }
    location(pet, info.work)
}

fn compact(value: i64) -> String {
    if value >= 100_000_000 {
        format!("{:.2} 亿", value as f64 / 100_000_000.0)
    } else if value >= 10_000 {
        format!("{:.2} 万", value as f64 / 10_000.0)
    } else {
        comma(value)
    }
}

fn comma(value: i64) -> String {
    let numeric = value.unsigned_abs().to_string();
    let mut result = String::with_capacity(numeric.len() + numeric.len() / 3 + 1);
    if value < 0 {
        result.push('-');
    }
    for (index, digit) in numeric.bytes().enumerate() {
        if index > 0 && (numeric.len() - index) % 3 == 0 {
            result.push(',');
        }
        result.push(digit as char);
    }
    result
}

struct Fonts {
    caption: Font,
    body: Font,
    heading: Font,
    amount: Font,
}

impl Fonts {
    unsafe fn new() -> Self {
        let family = wide("Microsoft YaHei UI");
        let create = |height: i32, weight: i32| {
            CreateFontW(
                -height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                family.as_ptr(),
            )
        };
        Self {
            caption: create(12, 400),
            body: create(14, 400),
            heading: create(17, 700),
            amount: create(38, 700),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.caption, self.body, self.heading, self.amount] {
            if !font.is_null() {
                unsafe { DeleteObject(font) };
            }
        }
    }
}

struct Query {
    days: u32,
    receiver: Receiver<Result<Snapshot, usage_store::UsageError>>,
}

struct Panel {
    hwnd: Hwnd,
    owner: Hwnd,
    controls: Vec<Hwnd>,
    list: Hwnd,
    list_background: Handle,
    fonts: Fonts,
    days: u32,
    app: App,
    selected_model: Option<usize>,
    snapshot: Option<Snapshot>,
    query: Option<Query>,
    status: &'static str,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}

impl Drop for Panel {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.list_background);
        }
    }
}

fn with_panel<R>(f: impl FnOnce(&mut Panel) -> R) -> Option<R> {
    PANEL.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

impl Panel {
    fn app_usage(&self) -> Option<&usage_store::AppUsage> {
        self.snapshot
            .as_ref()
            .map(|snapshot| &snapshot.apps[self.app as usize])
    }

    unsafe fn invalidate(&self) {
        InvalidateRect(self.hwnd, null(), 0);
        for &control in &self.controls {
            InvalidateRect(control, null(), 0);
        }
    }

    unsafe fn refresh(&mut self) {
        if self.query.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let hwnd = self.hwnd as usize;
        let days = self.days;
        if thread::Builder::new()
            .name("petdex-usage".into())
            .spawn(move || {
                if sender.send(usage_store::load(days)).is_ok() {
                    PostMessageW(hwnd as Hwnd, QUERY_DONE, 0, 0);
                }
            })
            .is_ok()
        {
            self.query = Some(Query { days, receiver });
            self.status = "正在读取 CC Switch…";
        } else {
            self.status = "无法启动读取，请点刷新重试";
        }
        self.invalidate();
    }

    unsafe fn complete_refresh(&mut self) {
        let Some(query) = self.query.as_ref() else {
            return;
        };
        let Ok(result) = query.receiver.try_recv() else {
            return;
        };
        let days = query.days;
        self.query = None;
        if days != self.days {
            self.refresh();
            return;
        }

        match result {
            Ok(snapshot) => {
                let selected = self
                    .selected_model
                    .and_then(|index| self.app_usage()?.models.get(index))
                    .map(|model| model.name.clone());
                let top = SendMessageW(self.list, LB_GETTOPINDEX, 0, 0).max(0) as usize;
                self.snapshot = Some(snapshot);
                self.fill_list(selected.as_deref(), top);
                self.status = "CC Switch · 已读取";
            }
            Err(error) => {
                eprintln!("petdex-windows: usage read failed: {error}");
                self.status = "暂时无法读取 CC Switch 用量，请点刷新重试";
            }
        }
        self.invalidate();
    }

    unsafe fn fill_list(&mut self, selection: Option<&str>, top: usize) {
        SendMessageW(self.list, 0x000B, 0, 0); // WM_SETREDRAW
        SendMessageW(self.list, LB_RESETCONTENT, 0, 0);
        self.selected_model = None;
        if let Some(usage) = self.app_usage() {
            let mut selected = None;
            for (index, model) in usage.models.iter().enumerate() {
                let label = wide(&format!(
                    "{}\t{}\t{}",
                    model.name,
                    comma(model.counts.total()),
                    comma(model.counts.requests)
                ));
                SendMessageW(self.list, LB_ADDSTRING, 0, label.as_ptr() as isize);
                if selection == Some(&model.name) {
                    SendMessageW(self.list, LB_SETCURSEL, index, 0);
                    selected = Some(index);
                }
            }
            SendMessageW(
                self.list,
                LB_SETTOPINDEX,
                top.min(usage.models.len().saturating_sub(1)),
                0,
            );
            self.selected_model = selected;
        }
        SendMessageW(self.list, 0x000B, 1, 0);
        InvalidateRect(self.list, null(), 0);
    }

    unsafe fn command(&mut self, id: usize, notification: usize) {
        match id {
            REFRESH => self.refresh(),
            MODEL_LIST if notification == 1 => {
                self.selected_model =
                    usize::try_from(SendMessageW(self.list, LB_GETCURSEL, 0, 0)).ok();
                InvalidateRect(self.hwnd, null(), 0);
            }
            id if (RANGE_START..RANGE_START + DAY_OPTIONS.len()).contains(&id) => {
                let days = DAY_OPTIONS[id - RANGE_START].0;
                if self.days != days {
                    self.days = days;
                    self.snapshot = None;
                    self.fill_list(None, 0);
                    self.refresh();
                    self.invalidate();
                }
            }
            id if (APP_START..APP_START + App::ALL.len()).contains(&id) => {
                let app = App::ALL[id - APP_START];
                if self.app != app {
                    self.app = app;
                    self.fill_list(None, 0);
                    self.invalidate();
                }
            }
            _ => {}
        }
    }

    unsafe fn render(&self, dc: Hdc) {
        fill(dc, rect(0, 0, WIDTH, HEIGHT), BACKGROUND);
        text(
            dc,
            self.fonts.heading,
            "鲸鱼娘用量",
            rect(20, 9, 240, 38),
            INK,
            0,
        );
        rounded(dc, rect(14, 54, 436, 125), 20, HERO, None);
        text(
            dc,
            self.fonts.body,
            "四个 Agent 的用量",
            rect(28, 61, 240, 25),
            MUTED,
            0,
        );
        let total = self
            .snapshot
            .as_ref()
            .map_or_else(|| "—".into(), |s| compact(s.total()));
        text(dc, self.fonts.amount, &total, rect(26, 82, 265, 50), INK, 0);
        text(
            dc,
            self.fonts.body,
            "Token（含缓存）",
            rect(278, 88, 152, 25),
            MUTED,
            2,
        );
        if let Some(snapshot) = &self.snapshot {
            let first = snapshot.first_day.get(5..).unwrap_or(&snapshot.first_day);
            let last = snapshot.last_day.get(5..).unwrap_or(&snapshot.last_day);
            let range = format!("{} – {}", first.replace('-', "/"), last.replace('-', "/"));
            text(
                dc,
                self.fonts.body,
                &range,
                rect(278, 113, 152, 22),
                MUTED,
                2,
            );
        }

        rounded(dc, rect(14, 327, 436, 226), 20, CARD, None);
        let title = format!("{} · 模型用量", self.app.label());
        text(
            dc,
            self.fonts.heading,
            &title,
            rect(27, 332, 403, 30),
            INK,
            0,
        );
        text(
            dc,
            self.fonts.caption,
            "模型",
            rect(28, 363, 220, 23),
            MUTED,
            0,
        );
        text(
            dc,
            self.fonts.caption,
            "Token",
            rect(250, 363, 107, 23),
            MUTED,
            2,
        );
        text(
            dc,
            self.fonts.caption,
            "请求",
            rect(366, 363, 48, 23),
            MUTED,
            2,
        );
        fill(dc, rect(26, 386, 412, 1), DIVIDER);

        let current = self.app_usage();
        let details = current.and_then(|usage| {
            self.selected_model
                .and_then(|index| usage.models.get(index))
        });
        let scope = if let Some(model) = details {
            model.name.as_str()
        } else {
            "所选 Agent 合计"
        };
        let counts = details
            .map(|model| &model.counts)
            .or_else(|| current.map(|usage| &usage.counts));
        let metrics: [(&str, fn(&Counts) -> i64); 4] = [
            ("新增输入", |c| c.input),
            ("输出", |c| c.output),
            ("缓存读取", |c| c.cache_read),
            ("缓存写入", |c| c.cache_write),
        ];
        for (index, (label, amount)) in metrics.into_iter().enumerate() {
            let x = 26 + index as i32 * 104;
            rounded(dc, rect(x, 506, 100, 38), 11, LIST_BG, None);
            text(
                dc,
                self.fonts.caption,
                label,
                rect(x + 7, 508, 86, 16),
                MUTED,
                0,
            );
            let formatted = counts.map_or_else(|| "—".into(), |c| compact(amount(c)));
            text(
                dc,
                self.fonts.body,
                &formatted,
                rect(x + 7, 523, 86, 18),
                INK,
                0,
            );
        }
        text(
            dc,
            self.fonts.caption,
            scope,
            rect(27, 486, 410, 19),
            MUTED,
            0,
        );
        text(
            dc,
            self.fonts.caption,
            self.status,
            rect(18, 562, 425, 26),
            MUTED,
            0,
        );
    }

    unsafe fn draw_item(&self, item: &DrawItem) {
        let id = item.control_id as usize;
        let r = item.rect;
        let pressed = item.state & 1 != 0;
        let focused = item.state & 0x10 != 0;
        let inset = |x, y, w, h| rect(r.left + x, r.top + y, w, h);
        let width = r.right - r.left;
        let height = r.bottom - r.top;

        if id == MODEL_LIST {
            let index = item.item_id as usize;
            let model = self.app_usage().and_then(|usage| usage.models.get(index));
            let bg = if pressed {
                SELECTED
            } else if index % 2 == 1 {
                CARD
            } else {
                LIST_BG
            };
            fill(item.dc, r, bg);
            if let Some(model) = model {
                text(
                    item.dc,
                    self.fonts.body,
                    &model.name,
                    inset(4, 0, width - 171, height),
                    INK,
                    0,
                );
                text(
                    item.dc,
                    self.fonts.body,
                    &comma(model.counts.total()),
                    inset(width - 168, 0, 110, height),
                    INK,
                    2,
                );
                text(
                    item.dc,
                    self.fonts.caption,
                    &comma(model.counts.requests),
                    inset(width - 54, 0, 48, height),
                    MUTED,
                    2,
                );
            } else if item.item_id == u32::MAX {
                let hint = if self.query.is_some() {
                    "正在读取…"
                } else {
                    "此时间范围暂无模型记录"
                };
                text(
                    item.dc,
                    self.fonts.body,
                    hint,
                    inset(4, 0, width - 8, height.max(23)),
                    MUTED,
                    0,
                );
            }
        } else if (APP_START..APP_START + App::ALL.len()).contains(&id) {
            let index = id - APP_START;
            let accent = ACCENTS[index];
            let selected = index == self.app as usize;
            fill(item.dc, r, BACKGROUND);
            rounded(
                item.dc,
                r,
                16,
                if selected || pressed { SELECTED } else { CARD },
                selected.then_some(accent),
            );
            text(
                item.dc,
                self.fonts.body,
                App::ALL[index].label(),
                inset(14, 5, width - 28, 19),
                accent,
                0,
            );
            let value = self
                .snapshot
                .as_ref()
                .map_or_else(|| "—".into(), |s| compact(s.apps[index].counts.total()));
            text(
                item.dc,
                self.fonts.heading,
                &value,
                inset(14, 24, width - 28, 25),
                INK,
                0,
            );
        } else {
            let (label, selected, bg) = if let Some(index) = id
                .checked_sub(RANGE_START)
                .filter(|i| *i < DAY_OPTIONS.len())
            {
                let (days, label) = DAY_OPTIONS[index];
                (label, self.days == days, HERO)
            } else {
                (if id == CLOSE { "关闭" } else { "刷新" }, false, BACKGROUND)
            };
            fill(item.dc, r, bg);
            rounded(
                item.dc,
                r,
                14,
                if selected || pressed {
                    ACCENTS[0]
                } else {
                    CARD
                },
                None,
            );
            text(
                item.dc,
                self.fonts.body,
                label,
                r,
                if selected || pressed { BACKGROUND } else { INK },
                1,
            );
        }
        if focused {
            DrawFocusRect(item.dc, &inset(2, 2, width - 4, height - 4));
        }
    }
}

unsafe fn fill(dc: Hdc, area: Rect, color: u32) {
    let brush = CreateSolidBrush(color);
    if !brush.is_null() {
        FillRect(dc, &area, brush);
        DeleteObject(brush);
    }
}

unsafe fn rounded(dc: Hdc, area: Rect, diameter: i32, color: u32, border: Option<u32>) {
    let brush = CreateSolidBrush(color);
    if brush.is_null() {
        return;
    }
    let pen = border.map_or_else(|| GetStockObject(8), |color| CreatePen(0, 1, color));
    let old_brush = SelectObject(dc, brush);
    let old_pen = SelectObject(dc, pen);
    RoundRect(
        dc,
        area.left,
        area.top,
        area.right,
        area.bottom,
        diameter,
        diameter,
    );
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(brush);
    if border.is_some() && !pen.is_null() {
        DeleteObject(pen);
    }
}

unsafe fn text(dc: Hdc, font: Font, value: &str, mut area: Rect, color: u32, alignment: u32) {
    let wide = wide(value);
    let previous = SelectObject(dc, font);
    SetTextColor(dc, color);
    SetBkMode(dc, 1);
    DrawTextW(
        dc,
        wide.as_ptr(),
        -1,
        &mut area,
        alignment | 4 | 0x20 | 0x800 | 0x8000,
    );
    SelectObject(dc, previous);
}

unsafe fn control(hwnd: Hwnd, class: &str, label: &str, style: u32, id: usize, area: Rect) -> Hwnd {
    CreateWindowExW(
        0,
        wide(class).as_ptr(),
        wide(label).as_ptr(),
        WS_CHILD_VISIBLE_TABSTOP | style,
        area.left,
        area.top,
        area.right - area.left,
        area.bottom - area.top,
        hwnd,
        id as Handle,
        GetModuleHandleW(null()),
        null_mut(),
    )
}

unsafe fn create_panel(hwnd: Hwnd, owner: Hwnd) -> Option<Panel> {
    let mut controls = Vec::with_capacity(10);
    let create_button = |id, label, area| control(hwnd, "BUTTON", label, 0xB, id, area);
    for (i, (_, label)) in DAY_OPTIONS.iter().enumerate() {
        controls.push(create_button(
            RANGE_START + i,
            label,
            rect(27 + 81 * i as i32, 139, 74, 28),
        ));
    }
    for (i, app) in App::ALL.into_iter().enumerate() {
        let x = 14 + (i as i32 % 2) * 222;
        let y = 190 + (i as i32 / 2) * 66;
        controls.push(create_button(
            APP_START + i,
            app.label(),
            rect(x, y, 214, 58),
        ));
    }
    controls.push(create_button(REFRESH, "刷新", rect(317, 13, 59, 28)));
    controls.push(create_button(CLOSE, "关闭", rect(386, 13, 59, 28)));

    // LBS_NOTIFY, OWNERDRAWFIXED, HASSTRINGS and WS_VSCROLL.
    let list = control(
        hwnd,
        "LISTBOX",
        "模型用量",
        0x0020_0000 | 0x0051,
        MODEL_LIST,
        rect(26, 387, 412, 98),
    );
    if list.is_null() || controls.iter().any(|hwnd| hwnd.is_null()) {
        return None;
    }
    SendMessageW(list, LB_SETITEMHEIGHT, 0, 24);
    controls.push(list);
    Some(Panel {
        hwnd,
        owner,
        controls,
        list,
        list_background: CreateSolidBrush(LIST_BG),
        fonts: Fonts::new(),
        days: 7,
        app: App::Dsh,
        selected_model: None,
        snapshot: None,
        query: None,
        status: "",
    })
}

pub unsafe fn open(owner: Hwnd) {
    if let Some(hwnd) = with_panel(|panel| panel.hwnd) {
        ShowWindow(hwnd, 5);
        SetForegroundWindow(hwnd);
        return;
    }
    let instance = GetModuleHandleW(null());
    let class_name = wide(CLASS_NAME);
    let class = WndClass {
        size: size_of::<WndClass>() as u32,
        style: 3,
        proc: window_proc,
        cls_extra: 0,
        wnd_extra: 0,
        instance,
        icon: null_mut(),
        cursor: LoadCursorW(null_mut(), 32512 as *const u16),
        background: null_mut(),
        menu_name: null(),
        name: class_name.as_ptr(),
        small_icon: null_mut(),
    };
    if RegisterClassExW(&class) == 0 && GetLastError() != 1410 {
        return;
    }
    let (x, y) = screen_position(owner);
    let hwnd = CreateWindowExW(
        0x80 | 0x0001_0000,
        class_name.as_ptr(),
        wide("鲸鱼娘用量").as_ptr(),
        0x8000_0000 | 0x0200_0000,
        x,
        y,
        WIDTH,
        HEIGHT,
        owner,
        null_mut(),
        instance,
        null_mut(),
    );
    if hwnd.is_null() {
        return;
    }
    let Some(panel) = create_panel(hwnd, owner) else {
        DestroyWindow(hwnd);
        return;
    };
    let region = CreateRoundRectRgn(0, 0, WIDTH + 1, HEIGHT + 1, 26, 26);
    if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
        DeleteObject(region);
    }
    PANEL.with(|cell| *cell.borrow_mut() = Some(panel));
    ShowWindow(hwnd, 5);
    SetForegroundWindow(hwnd);
    SetTimer(hwnd, REFRESH_TIMER, REFRESH_INTERVAL_MS, null());
    with_panel(|panel| panel.refresh());
}

pub unsafe fn follow_pet(owner: Hwnd) {
    if let Some(hwnd) = with_panel(|panel| (panel.owner == owner).then_some(panel.hwnd)).flatten() {
        let (x, y) = screen_position(owner);
        SetWindowPos(hwnd, null_mut(), x, y, 0, 0, 0x0001 | 0x0004 | 0x0010);
    }
}

pub unsafe fn close() {
    if let Some(hwnd) = with_panel(|panel| panel.hwnd) {
        DestroyWindow(hwnd);
    }
}

pub unsafe fn handle_dialog_message(message: *mut c_void) -> bool {
    with_panel(|panel| panel.hwnd).is_some_and(|hwnd| IsDialogMessageW(hwnd, message) != 0)
}

unsafe extern "system" fn window_proc(
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match message {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut paint = zeroed();
            let dc = BeginPaint(hwnd, &mut paint);
            if with_panel(|panel| panel.render(dc)).is_none() {
                fill(dc, paint.rect, BACKGROUND);
            }
            EndPaint(hwnd, &paint);
            0
        }
        WM_DRAWITEM => {
            if let Some(item) = (lparam as *const DrawItem).as_ref() {
                return with_panel(|panel| panel.draw_item(item)).is_some() as isize;
            }
            0
        }
        WM_CTLCOLORLISTBOX => {
            if let Some(brush) = with_panel(|panel| panel.list_background) {
                return brush as isize;
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_KEYDOWN if wparam == 0x1B => {
            DestroyWindow(hwnd);
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            if id == CLOSE || id == 2 {
                DestroyWindow(hwnd);
            } else {
                with_panel(|panel| panel.command(id, (wparam >> 16) & 0xFFFF));
            }
            0
        }
        WM_TIMER if wparam == REFRESH_TIMER => {
            with_panel(|panel| panel.refresh());
            0
        }
        QUERY_DONE => {
            with_panel(|panel| panel.complete_refresh());
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, REFRESH_TIMER);
            PANEL.with(|cell| {
                if cell
                    .borrow()
                    .as_ref()
                    .is_some_and(|panel| panel.hwnd == hwnd)
                {
                    cell.borrow_mut().take();
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_docks_above_pet_with_negative_monitor_coordinates() {
        let work = rect(-1920, 0, 1920, 1040);
        let pet = rect(-210, 818, 200, 200);
        assert_eq!(location(pet, work), (-472, 206));
    }

    #[test]
    fn abbreviations_keep_the_base_unit() {
        assert_eq!(compact(364_492_034), "3.64 亿");
        assert_eq!(compact(52_780_579), "5278.06 万");
        assert_eq!(comma(52_780_579), "52,780,579");
    }
}
