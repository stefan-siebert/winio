use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
};

use inherit_methods_macro::inherit_methods;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::ClientToScreen,
    UI::{
        Controls::{
            HDF_SORTDOWN, HDF_SORTUP, HDI_FORMAT, HDITEMW, HDM_GETITEMW, HDM_SETITEMW, LVCF_FMT,
            LVCF_TEXT, LVCF_WIDTH, LVCFMT_CENTER, LVCFMT_LEFT, LVCFMT_RIGHT, LVCOLUMNW, LVIF_STATE,
            LVIF_TEXT, LVIS_FOCUSED, LVIS_SELECTED, LVITEMW, LVM_DELETECOLUMN, LVM_ENSUREVISIBLE,
            LVM_GETCOLUMNWIDTH, LVM_GETCOUNTPERPAGE, LVM_GETITEMRECT, LVIR_BOUNDS, LVM_GETHEADER, LVM_GETITEMCOUNT,
            LVM_GETNEXTITEM, LVM_GETSELECTEDCOUNT, LVM_GETTOPINDEX, LVM_INSERTCOLUMNW,
            LVM_REDRAWITEMS, LVM_SETCOLUMNWIDTH, LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMCOUNT,
            LVM_SETITEMSTATE, LVN_COLUMNCLICK, LVN_GETDISPINFOW, LVN_ITEMACTIVATE, LVN_ITEMCHANGED,
            LVN_ODCACHEHINT, LVN_ODSTATECHANGED, LVNI_FOCUSED, LVNI_SELECTED, LVS_EX_DOUBLEBUFFER,
            LVS_EX_FULLROWSELECT, LVS_EX_HEADERDRAGDROP, LVS_OWNERDATA, LVS_REPORT,
            LVS_SHOWSELALWAYS, LVS_SINGLESEL, LVSICF_NOSCROLL, NM_RCLICK, NMHDR, NMITEMACTIVATE, NMLISTVIEW,
            NMLVCACHEHINT, NMLVDISPINFOW, WC_LISTVIEWW,
        },
        Input::KeyboardAndMouse::VK_RETURN,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GetParent, SetForegroundWindow, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TPM_TOPALIGN,
            SendMessageW, TrackPopupMenuEx, WM_CONTEXTMENU, WM_NOTIFY, WM_GETDLGCODE, WM_KEYDOWN, WM_CHAR,
            MSG, DLGC_WANTMESSAGE, WS_CHILD, WS_EX_CLIENTEDGE, WS_TABSTOP, WS_VISIBLE,
        },
    },
};
use winio_callback::Callback;
use winio_handle::{AsContainer, AsWidget};
use winio_pollable::GlobalRuntime;
use winio_primitive::{HAlign, Measurement, Point, Size};
use winio_ui_windows_common::syscall;

use crate::{
    Result,
    menu::{OwnedMenu, set_menu_owner},
    widgets::Widget,
};

/// Supplies the text of one cell, synchronously, while the control paints.
pub type CellProvider = Box<dyn Fn(usize, usize) -> String>;

/// Something the user did to a [`VirtualTable`] row, reported after the fact.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VirtualTableAction {
    /// Double click or Enter on a row.
    Activate(usize),
    /// Right click; `None` below the last row. The point is in the table's
    /// client coordinates, logical units.
    ContextMenu(Option<usize>, Point),
    /// A column header was clicked.
    ColumnClick(usize),
}

#[derive(Default)]
struct State {
    provider: RefCell<Option<CellProvider>>,
    /// Latest range the control said it is about to paint.
    visible: Callback<Range<usize>>,
    select: Callback<()>,
    action: Callback<VirtualTableAction>,
    /// The list view, so the parent subclass only answers for its own child.
    hwnd: Cell<usize>,
    dpi: Cell<u32>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State").field("hwnd", &self.hwnd).finish()
    }
}

/// A report-style list view whose rows exist only as a count: the control
/// asks [`CellProvider`] for the cells it paints (`LVS_OWNERDATA`), so a
/// million rows cost no more than fifty.
#[derive(Debug)]
pub struct VirtualTable {
    handle: Widget,
    /// The context menu; items are added as children of the table.
    menu: OwnedMenu,
    parent: HWND,
    state: Rc<State>,
    multiple: bool,
}

/// Notifications go to the parent window, so the parent is subclassed: one
/// subclass per table, keyed by the table's HWND.
unsafe extern "system" fn parent_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    // Shift+F10 / the menu key: the list view forwards WM_CONTEXTMENU with
    // no position. A right click is reported through NM_RCLICK instead (and
    // comes here with a position, which is ignored so it is not reported
    // twice).
    if msg == WM_CONTEXTMENU && lparam == -1 {
        let state = unsafe { &*(data as *const State) };
        if wparam == state.hwnd.get() {
            let lv = wparam as HWND;
            let focused = unsafe { SendMessageW(lv, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as LPARAM) };
            let row = (focused >= 0).then_some(focused as usize);
            let mut rect = RECT { left: LVIR_BOUNDS as i32, ..unsafe { std::mem::zeroed() } };
            if let Some(r) = row {
                unsafe { SendMessageW(lv, LVM_GETITEMRECT, r, &mut rect as *mut _ as LPARAM) };
            } else {
                rect = unsafe { std::mem::zeroed() };
            }
            let scale = 96.0 / state.dpi.get().max(1) as f64;
            let pt = Point::new(rect.left as f64 * scale + 8.0, rect.bottom as f64 * scale);
            state
                .action
                .signal::<GlobalRuntime>(VirtualTableAction::ContextMenu(row, pt));
            return 0;
        }
    }
    if msg == WM_NOTIFY {
        let state = data as *const State;
        // The table keeps the allocation alive while the subclass exists;
        // retain it so a callback that drops the table cannot free it under us.
        unsafe { Rc::increment_strong_count(state) };
        let state = unsafe { Rc::from_raw(state) };
        let hdr = unsafe { &*(lparam as *const NMHDR) };
        if hdr.hwndFrom as usize == state.hwnd.get()
            && let Some(r) = unsafe { handle_notify(&state, hdr, lparam) }
        {
            return r;
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

unsafe fn handle_notify(state: &State, hdr: &NMHDR, lparam: LPARAM) -> Option<LRESULT> {
    match hdr.code {
        LVN_GETDISPINFOW => {
            let info = unsafe { &mut *(lparam as *mut NMLVDISPINFOW) };
            let item = &mut info.item;
            if item.mask & LVIF_TEXT != 0 && !item.pszText.is_null() && item.cchTextMax > 0 {
                let text = match state.provider.try_borrow() {
                    Ok(p) => p
                        .as_ref()
                        .map(|f| f(item.iItem as usize, item.iSubItem as usize))
                        .unwrap_or_default(),
                    Err(_) => String::new(),
                };
                let cap = item.cchTextMax as usize - 1;
                let buf = unsafe { std::slice::from_raw_parts_mut(item.pszText, cap + 1) };
                let mut n = 0;
                for u in text.encode_utf16() {
                    if n == cap {
                        break;
                    }
                    buf[n] = u;
                    n += 1;
                }
                buf[n] = 0;
            }
            Some(0)
        }
        LVN_ODCACHEHINT => {
            let hint = unsafe { &*(lparam as *const NMLVCACHEHINT) };
            if hint.iFrom >= 0 && hint.iTo >= hint.iFrom {
                state
                    .visible
                    .signal::<GlobalRuntime>(hint.iFrom as usize..hint.iTo as usize + 1);
            }
            Some(0)
        }
        LVN_ITEMCHANGED => {
            let nm = unsafe { &*(lparam as *const NMLISTVIEW) };
            if (nm.uNewState ^ nm.uOldState) & LVIS_SELECTED != 0 {
                state.select.signal::<GlobalRuntime>(());
            }
            None
        }
        LVN_ODSTATECHANGED => {
            state.select.signal::<GlobalRuntime>(());
            None
        }
        LVN_ITEMACTIVATE => {
            let nm = unsafe { &*(lparam as *const NMITEMACTIVATE) };
            if nm.iItem >= 0 {
                state
                    .action
                    .signal::<GlobalRuntime>(VirtualTableAction::Activate(nm.iItem as usize));
            }
            None
        }
        NM_RCLICK => {
            let nm = unsafe { &*(lparam as *const NMITEMACTIVATE) };
            let row = (nm.iItem >= 0).then_some(nm.iItem as usize);
            let scale = 96.0 / state.dpi.get().max(1) as f64;
            let pt = Point::new(nm.ptAction.x as f64 * scale, nm.ptAction.y as f64 * scale);
            state
                .action
                .signal::<GlobalRuntime>(VirtualTableAction::ContextMenu(row, pt));
            None
        }
        LVN_COLUMNCLICK => {
            let nm = unsafe { &*(lparam as *const NMLISTVIEW) };
            state
                .action
                .signal::<GlobalRuntime>(VirtualTableAction::ColumnClick(nm.iSubItem as usize));
            None
        }
        _ => None,
    }
}

/// The list view's own subclass. Enter is the list's, not the dialog
/// navigation's (`IsDialogMessage` would make it a default-button press), and
/// it activates the focused row exactly once: the control itself reports
/// Enter twice through `NM_RETURN` (key down and the character), and not as
/// `LVN_ITEMACTIVATE` at all.
unsafe extern "system" fn list_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    match msg {
        WM_GETDLGCODE if lparam != 0 => {
            let m = unsafe { &*(lparam as *const MSG) };
            if (m.message == WM_KEYDOWN || m.message == WM_CHAR) && m.wParam == VK_RETURN as usize {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
                    | DLGC_WANTMESSAGE as LRESULT;
            }
        }
        WM_KEYDOWN if wparam == VK_RETURN as usize => {
            let state = unsafe { &*(data as *const State) };
            let focused =
                unsafe { SendMessageW(hwnd, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as LPARAM) };
            if focused >= 0 {
                state
                    .action
                    .signal::<GlobalRuntime>(VirtualTableAction::Activate(focused as usize));
            }
            return 0;
        }
        WM_CHAR if wparam == VK_RETURN as usize => return 0,
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

fn create(parent: HWND, multiple: bool) -> Result<Widget> {
    let mut style = WS_CHILD
        | WS_VISIBLE
        | WS_TABSTOP
        | LVS_REPORT
        | LVS_OWNERDATA
        | LVS_SHOWSELALWAYS;
    if !multiple {
        style |= LVS_SINGLESEL;
    }
    let handle = Widget::new(WC_LISTVIEWW, style, WS_EX_CLIENTEDGE, parent)?;
    let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP;
    handle.send_message(LVM_SETEXTENDEDLISTVIEWSTYLE, ex as _, ex as _);
    Ok(handle)
}

#[inherit_methods(from = "self.handle")]
impl VirtualTable {
    pub fn new(parent: impl AsContainer) -> Result<Self> {
        let parent = parent.as_container().as_win32();
        let handle = create(parent, false)?;
        let state = Rc::new(State::default());
        let menu = OwnedMenu::new_popup()?;
        set_menu_owner(&menu, parent);
        let mut this = Self {
            handle,
            menu,
            parent,
            state,
            multiple: false,
        };
        this.attach()?;
        Ok(this)
    }

    fn hwnd(&self) -> HWND {
        self.handle.as_widget().as_win32()
    }

    fn attach(&mut self) -> Result<()> {
        self.state.hwnd.set(self.hwnd() as usize);
        self.state.dpi.set(self.handle.dpi());
        syscall!(
            BOOL,
            SetWindowSubclass(
                self.parent,
                Some(parent_wnd_proc),
                self.hwnd() as usize,
                Rc::as_ptr(&self.state) as usize
            )
        )?;
        syscall!(
            BOOL,
            SetWindowSubclass(
                self.hwnd(),
                Some(list_wnd_proc),
                0,
                Rc::as_ptr(&self.state) as usize
            )
        )?;
        Ok(())
    }

    fn detach(&mut self) {
        unsafe {
            RemoveWindowSubclass(self.parent, Some(parent_wnd_proc), self.hwnd() as usize);
            RemoveWindowSubclass(self.hwnd(), Some(list_wnd_proc), 0);
        }
    }

    pub fn is_visible(&self) -> Result<bool>;

    pub fn set_visible(&mut self, v: bool) -> Result<()>;

    pub fn is_enabled(&self) -> Result<bool>;

    pub fn set_enabled(&mut self, v: bool) -> Result<()>;

    pub fn measure(&self) -> Result<Measurement> {
        Ok(Measurement::new(Size::new(200.0, 100.0), Size::zero()))
    }

    pub fn loc(&self) -> Result<Point>;

    pub fn set_loc(&mut self, p: Point) -> Result<()>;

    pub fn size(&self) -> Result<Size>;

    pub fn set_size(&mut self, v: Size) -> Result<()>;

    pub fn tooltip(&self) -> Result<String>;

    pub fn set_tooltip(&mut self, s: impl AsRef<str>) -> Result<()>;

    pub fn set_cell_provider(&mut self, f: CellProvider) {
        *self.state.provider.borrow_mut() = Some(f);
    }

    pub fn column_count(&self) -> Result<usize> {
        let header = self.handle.send_message(LVM_GETHEADER, 0, 0) as HWND;
        Ok(unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(
                header,
                windows_sys::Win32::UI::Controls::HDM_GETITEMCOUNT,
                0,
                0,
            )
        }
        .max(0) as usize)
    }

    pub fn insert_column(
        &mut self,
        i: usize,
        title: impl AsRef<str>,
        width: f64,
        align: HAlign,
    ) -> Result<()> {
        let mut title: Vec<u16> = title.as_ref().encode_utf16().chain([0]).collect();
        let col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
            fmt: match align {
                HAlign::Right => LVCFMT_RIGHT,
                HAlign::Center => LVCFMT_CENTER,
                _ => LVCFMT_LEFT,
            },
            cx: self.handle.size_l2d(Size::new(width, 0.0)).0,
            pszText: title.as_mut_ptr(),
            ..unsafe { std::mem::zeroed() }
        };
        let r = self
            .handle
            .send_message(LVM_INSERTCOLUMNW, i, &col as *const _ as LPARAM);
        if r < 0 {
            return Err(crate::Error::from_thread());
        }
        Ok(())
    }

    pub fn remove_column(&mut self, i: usize) -> Result<()> {
        self.handle.send_message(LVM_DELETECOLUMN, i, 0);
        Ok(())
    }

    pub fn column_width(&self, i: usize) -> Result<f64> {
        let w = self.handle.send_message(LVM_GETCOLUMNWIDTH, i, 0);
        Ok(self.handle.size_d2l((w as i32, 0)).width)
    }

    pub fn set_column_width(&mut self, i: usize, width: f64) -> Result<()> {
        let w = self.handle.size_l2d(Size::new(width, 0.0)).0;
        self.handle.send_message(LVM_SETCOLUMNWIDTH, i, w as LPARAM);
        Ok(())
    }

    /// `Some(true)` ascending, `Some(false)` descending, `None` no arrow.
    pub fn set_sort_indicator(&mut self, column: usize, order: Option<bool>) -> Result<()> {
        let header = self.handle.send_message(LVM_GETHEADER, 0, 0) as HWND;
        let mut item: HDITEMW = unsafe { std::mem::zeroed() };
        item.mask = HDI_FORMAT;
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;
            SendMessageW(header, HDM_GETITEMW, column, &mut item as *mut _ as LPARAM);
            item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
            match order {
                Some(true) => item.fmt |= HDF_SORTUP,
                Some(false) => item.fmt |= HDF_SORTDOWN,
                None => {}
            }
            SendMessageW(header, HDM_SETITEMW, column, &item as *const _ as LPARAM);
        }
        Ok(())
    }

    pub fn row_count(&self) -> Result<usize> {
        Ok(self.handle.send_message(LVM_GETITEMCOUNT, 0, 0).max(0) as usize)
    }

    /// Sets the row count and repaints; the scroll position is kept.
    pub fn set_row_count(&mut self, n: usize) -> Result<()> {
        self.handle
            .send_message(LVM_SETITEMCOUNT, n, LVSICF_NOSCROLL as LPARAM);
        Ok(())
    }

    /// The cells of these rows changed: ask the provider again.
    pub fn invalidate_rows(&mut self, rows: Range<usize>) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.handle
            .send_message(LVM_REDRAWITEMS, rows.start, (rows.end - 1) as LPARAM);
        Ok(())
    }

    /// Rows currently on screen (top row and a page's worth below it).
    pub fn visible_rows(&self) -> Result<Range<usize>> {
        let top = self.handle.send_message(LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        let per = self.handle.send_message(LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize;
        let end = (top + per + 1).min(self.row_count()?);
        Ok(top..end.max(top))
    }

    pub fn scroll_to(&mut self, row: usize) -> Result<()> {
        self.handle.send_message(LVM_ENSUREVISIBLE, row, 0);
        Ok(())
    }

    /// Show the context menu at a point in the table's client coordinates
    /// (logical). Returns when the menu closes; a chosen item reports its
    /// click through its own event afterwards.
    pub fn popup(&self, at: Point) -> Result<()> {
        let (x, y) = self.handle.point_l2d(at);
        let mut pt = POINT { x, y };
        unsafe {
            ClientToScreen(self.hwnd(), &mut pt);
            SetForegroundWindow(self.parent);
            TrackPopupMenuEx(
                self.menu.0,
                TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                self.parent,
                std::ptr::null(),
            );
        }
        Ok(())
    }

    pub fn is_multiple(&self) -> Result<bool> {
        Ok(self.multiple)
    }

    pub fn set_multiple(&mut self, v: bool) -> Result<()> {
        if self.multiple == v {
            return Ok(());
        }
        // LVS_SINGLESEL cannot be toggled reliably on a live owner-data list:
        // recreate, carrying geometry, columns and count over.
        let parent = unsafe { GetParent(self.hwnd()) };
        let mut cols = vec![];
        for i in 0..self.column_count()? {
            cols.push(self.column_width(i)?);
        }
        let count = self.row_count()?;
        let (loc, size, visible, enabled) = (
            self.loc()?,
            self.size()?,
            self.is_visible()?,
            self.is_enabled()?,
        );
        let titles = self.column_titles()?;
        self.detach();
        self.handle = create(parent, v)?;
        self.parent = parent;
        self.attach()?;
        for (i, (w, t)) in cols.into_iter().zip(titles).enumerate() {
            self.insert_column(i, t, w, HAlign::Left)?;
        }
        self.set_row_count(count)?;
        self.set_loc(loc)?;
        self.set_size(size)?;
        self.set_visible(visible)?;
        self.set_enabled(enabled)?;
        self.multiple = v;
        Ok(())
    }

    fn column_titles(&self) -> Result<Vec<String>> {
        use windows_sys::Win32::UI::Controls::{LVCF_TEXT, LVM_GETCOLUMNW};
        let mut out = vec![];
        for i in 0..self.column_count()? {
            let mut buf = [0u16; 260];
            let mut col: LVCOLUMNW = unsafe { std::mem::zeroed() };
            col.mask = LVCF_TEXT;
            col.pszText = buf.as_mut_ptr();
            col.cchTextMax = buf.len() as i32;
            self.handle
                .send_message(LVM_GETCOLUMNW, i, &mut col as *mut _ as LPARAM);
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            out.push(String::from_utf16_lossy(&buf[..n]));
        }
        Ok(out)
    }

    pub fn selected_count(&self) -> Result<usize> {
        Ok(self.handle.send_message(LVM_GETSELECTEDCOUNT, 0, 0).max(0) as usize)
    }

    /// Selected rows in ascending order.
    pub fn selection(&self) -> Result<Vec<usize>> {
        let mut out = vec![];
        let mut i: isize = -1;
        loop {
            i = self
                .handle
                .send_message(LVM_GETNEXTITEM, i as usize, LVNI_SELECTED as LPARAM);
            if i < 0 {
                break;
            }
            out.push(i as usize);
        }
        Ok(out)
    }

    pub fn focused_row(&self) -> Result<Option<usize>> {
        let i = self
            .handle
            .send_message(LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as LPARAM);
        Ok((i >= 0).then_some(i as usize))
    }

    pub fn is_selected(&self, i: usize) -> Result<bool> {
        use windows_sys::Win32::UI::Controls::LVM_GETITEMSTATE;
        Ok(self
            .handle
            .send_message(LVM_GETITEMSTATE, i, LVIS_SELECTED as LPARAM) as u32
            & LVIS_SELECTED
            != 0)
    }

    pub fn set_selected(&mut self, i: usize, v: bool) -> Result<()> {
        let item = LVITEMW {
            mask: LVIF_STATE,
            state: if v { LVIS_SELECTED | LVIS_FOCUSED } else { 0 },
            stateMask: LVIS_SELECTED | LVIS_FOCUSED,
            ..unsafe { std::mem::zeroed() }
        };
        self.handle
            .send_message(LVM_SETITEMSTATE, i, &item as *const _ as LPARAM);
        Ok(())
    }

    pub async fn wait_select(&self) {
        self.state.select.wait().await
    }

    pub async fn wait_visible(&self) -> Range<usize> {
        self.state.visible.wait().await
    }

    pub async fn wait_action(&self) -> VirtualTableAction {
        self.state.action.wait().await
    }
}

impl Drop for VirtualTable {
    fn drop(&mut self) {
        self.detach();
    }
}

winio_handle::impl_as_widget!(VirtualTable, handle);
winio_handle::impl_as_menu_container!(VirtualTable, menu);
