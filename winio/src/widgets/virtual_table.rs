use std::ops::Range;

use inherit_methods_macro::inherit_methods;
use winio_elm::{Component, ComponentSender};
use winio_handle::BorrowedContainer;
use winio_primitive::{
    Enable, Failable, HAlign, Layoutable, Measurement, Point, Rect, Size, ToolTip, Visible,
};

pub use crate::sys::{CellProvider, VirtualTableAction};
use crate::{
    sys,
    sys::{Error, Result},
};

/// A table with columns whose rows exist only as a count. The native control
/// asks a [`CellProvider`] for the cells it is about to paint, so the cost does
/// not grow with the number of rows; the owner learns which rows are on screen
/// through [`VirtualTableEvent::Visible`] and fetches them on demand.
///
/// ## Platform specific
/// Win32 (`LVS_OWNERDATA` list view) and GTK (`ColumnView` over a
/// count-only list model) so far.
#[derive(Debug)]
pub struct VirtualTable {
    widget: sys::VirtualTable,
}

impl Failable for VirtualTable {
    type Error = Error;
}

#[inherit_methods(from = "self.widget")]
impl ToolTip for VirtualTable {
    fn tooltip(&self) -> Result<String>;

    fn set_tooltip(&mut self, s: impl AsRef<str>) -> Result<()>;
}

#[inherit_methods(from = "self.widget")]
impl VirtualTable {
    /// Install the function that renders a cell `(row, column)`. It runs
    /// synchronously while the control paints: it must not block, and it must
    /// not need a borrow the caller may hold while calling into this table.
    pub fn set_cell_provider(&mut self, f: impl Fn(usize, usize) -> String + 'static) {
        self.widget.set_cell_provider(Box::new(f))
    }

    /// Number of columns.
    pub fn column_count(&self) -> Result<usize>;

    /// Insert a column with a title, a width in logical units and an alignment.
    pub fn insert_column(
        &mut self,
        i: usize,
        title: impl AsRef<str>,
        width: f64,
        align: HAlign,
    ) -> Result<()>;

    /// Remove a column.
    pub fn remove_column(&mut self, i: usize) -> Result<()>;

    /// Width of a column in logical units.
    pub fn column_width(&self, i: usize) -> Result<f64>;

    /// Set the width of a column in logical units.
    pub fn set_column_width(&mut self, i: usize, width: f64) -> Result<()>;

    /// Show a sort arrow on a column header: `Some(true)` ascending,
    /// `Some(false)` descending, `None` none.
    pub fn set_sort_indicator(&mut self, column: usize, order: Option<bool>) -> Result<()>;

    /// Number of rows.
    pub fn row_count(&self) -> Result<usize>;

    /// Set the number of rows. Everything is repainted; the scroll position
    /// is kept, call [`VirtualTable::scroll_to`] for a fresh list.
    pub fn set_row_count(&mut self, n: usize) -> Result<()>;

    /// The cells of these rows changed; the provider is asked again.
    pub fn invalidate_rows(&mut self, rows: Range<usize>) -> Result<()>;

    /// The rows currently on screen.
    pub fn visible_rows(&self) -> Result<Range<usize>>;

    /// Scroll until the row is visible.
    pub fn scroll_to(&mut self, row: usize) -> Result<()>;

    /// Show the context menu — the [`MenuItem`](crate::menu::MenuItem)s
    /// created with this table as their parent — at a point in the table's
    /// coordinates, typically the one [`VirtualTableEvent::ContextMenu`]
    /// carried.
    pub fn popup(&self, at: Point) -> Result<()>;

    /// Whether several rows may be selected.
    pub fn is_multiple(&self) -> Result<bool>;

    /// Allow selecting several rows.
    pub fn set_multiple(&mut self, v: bool) -> Result<()>;

    /// Number of selected rows.
    pub fn selected_count(&self) -> Result<usize>;

    /// The selected rows, ascending.
    pub fn selection(&self) -> Result<Vec<usize>>;

    /// The row with the keyboard focus.
    pub fn focused_row(&self) -> Result<Option<usize>>;

    /// Whether a row is selected.
    pub fn is_selected(&self, i: usize) -> Result<bool>;

    /// Select or deselect a row.
    pub fn set_selected(&mut self, i: usize, v: bool) -> Result<()>;
}

#[inherit_methods(from = "self.widget")]
impl Visible for VirtualTable {
    fn is_visible(&self) -> Result<bool>;

    fn set_visible(&mut self, v: bool) -> Result<()>;
}

#[inherit_methods(from = "self.widget")]
impl Enable for VirtualTable {
    fn is_enabled(&self) -> Result<bool>;

    fn set_enabled(&mut self, v: bool) -> Result<()>;
}

#[inherit_methods(from = "self.widget")]
impl Layoutable for VirtualTable {
    fn loc(&self) -> Result<Point>;

    fn set_loc(&mut self, p: Point) -> Result<()>;

    fn size(&self) -> Result<Size>;

    fn set_size(&mut self, s: Size) -> Result<()>;

    fn measure(&mut self) -> Result<Measurement>;
}

/// Events of [`VirtualTable`].
#[derive(Debug)]
#[non_exhaustive]
pub enum VirtualTableEvent {
    /// The selection changed.
    Select,
    /// The control is about to paint these rows; fetch what is missing and
    /// call [`VirtualTable::invalidate_rows`].
    Visible(Range<usize>),
    /// A row was activated (double click, Enter).
    Activate(usize),
    /// Right click on a row (`None`: empty area), at a point in the table's
    /// coordinates.
    ContextMenu(Option<usize>, Point),
    /// A column header was clicked.
    ColumnClick(usize),
}

/// Messages of [`VirtualTable`].
#[derive(Debug)]
#[non_exhaustive]
pub enum VirtualTableMessage {
    /// Set the row count.
    SetRowCount(usize),
    /// Repaint these rows.
    Invalidate(Range<usize>),
    /// Set the rect.
    SetRect(Rect),
    /// Set the enabled state.
    SetEnabled(bool),
    /// Set the visible state.
    SetVisible(bool),
}

impl Component for VirtualTable {
    type Error = Error;
    type Event = VirtualTableEvent;
    type Init<'a> = BorrowedContainer<'a>;
    type Message = VirtualTableMessage;

    async fn init(init: Self::Init<'_>, _sender: &ComponentSender<Self>) -> Result<Self> {
        let widget = sys::VirtualTable::new(init)?;
        Ok(Self { widget })
    }

    async fn start(&mut self, sender: &ComponentSender<Self>) -> ! {
        let select = async {
            loop {
                self.widget.wait_select().await;
                sender.output(VirtualTableEvent::Select);
            }
        };
        let visible = async {
            loop {
                let r = self.widget.wait_visible().await;
                sender.output(VirtualTableEvent::Visible(r));
            }
        };
        let action = async {
            loop {
                let e = match self.widget.wait_action().await {
                    VirtualTableAction::Activate(i) => VirtualTableEvent::Activate(i),
                    VirtualTableAction::ContextMenu(i, p) => VirtualTableEvent::ContextMenu(i, p),
                    VirtualTableAction::ColumnClick(c) => VirtualTableEvent::ColumnClick(c),
                };
                sender.output(e);
            }
        };
        futures_util::future::join3(select, visible, action).await.0
    }

    async fn update(
        &mut self,
        message: Self::Message,
        _sender: &ComponentSender<Self>,
    ) -> Result<bool> {
        match message {
            VirtualTableMessage::SetRowCount(n) => {
                self.set_row_count(n)?;
                Ok(false)
            }
            VirtualTableMessage::Invalidate(r) => {
                self.invalidate_rows(r)?;
                Ok(false)
            }
            VirtualTableMessage::SetRect(rect) => {
                self.set_rect(rect)?;
                Ok(true)
            }
            VirtualTableMessage::SetEnabled(v) => {
                self.set_enabled(v)?;
                Ok(false)
            }
            VirtualTableMessage::SetVisible(v) => {
                self.set_visible(v)?;
                Ok(true)
            }
        }
    }
}

winio_handle::impl_as_widget!(VirtualTable, widget);
winio_handle::impl_as_menu_container!(VirtualTable, widget);
