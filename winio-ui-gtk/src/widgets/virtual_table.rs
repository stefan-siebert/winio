use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ops::Range,
    rc::Rc,
};

use gtk4::{gio, glib, prelude::*, subclass::prelude::ObjectSubclassIsExt};
use inherit_methods_macro::inherit_methods;
use winio_callback::Callback;
use winio_handle::{AsContainer, AsMenuContainer, BorrowedMenuContainer};
use winio_primitive::{HAlign, Measurement, Point, Size};

use crate::{GlobalRuntime, Result, widgets::Widget};

/// Supplies the text of one cell, synchronously, while the view binds a row.
pub type CellProvider = Box<dyn Fn(usize, usize) -> String>;

/// Something the user did to a [`VirtualTable`] row, reported after the fact.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VirtualTableAction {
    /// Double click or Enter on a row.
    Activate(usize),
    /// Right click (or the menu key); `None` below the last row. The point is
    /// in the table's coordinates, logical units.
    ContextMenu(Option<usize>, Point),
    /// A column header was clicked.
    ColumnClick(usize),
}

#[derive(Default)]
struct State {
    provider: RefCell<Option<CellProvider>>,
    /// Labels currently bound to a row, per row and column: what
    /// `invalidate_rows` refreshes without touching the model, so the
    /// selection of those rows survives.
    bound: RefCell<HashMap<u32, Vec<glib::WeakRef<gtk4::Label>>>>,
    visible_scheduled: Cell<bool>,
    /// The row bound last: the view is where it was just painting.
    last_bound: Cell<u32>,
    last_visible: RefCell<Range<usize>>,
    /// Set while the table itself moves the sort indicator, so that is not
    /// reported as a header click.
    sorting: Cell<bool>,
    columns: RefCell<Vec<gtk4::ColumnViewColumn>>,
    visible: Callback<Range<usize>>,
    select: Callback<()>,
    action: Callback<VirtualTableAction>,
}

impl State {
    fn cell_text(&self, row: u32, col: usize) -> String {
        match self.provider.try_borrow() {
            Ok(p) => p
                .as_ref()
                .map(|f| f(row as usize, col))
                .unwrap_or_default(),
            Err(_) => String::new(),
        }
    }

    /// The bound rows are what the view shows plus GTK's overscan; report
    /// their span once per main-loop turn.
    fn schedule_visible(self: &Rc<Self>) {
        if self.visible_scheduled.replace(true) {
            return;
        }
        let this = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(this) = this.upgrade() else { return };
            this.visible_scheduled.set(false);
            let range = this.bound_range();
            if range.is_empty() || *this.last_visible.borrow() == range {
                return;
            }
            *this.last_visible.borrow_mut() = range.clone();
            this.visible.signal::<GlobalRuntime>(range);
        });
    }

    /// The contiguous run of bound rows around the row bound last. Right
    /// after a jump GTK still holds rows bound at the old position, so the
    /// span of all bound rows would cover everything in between.
    fn bound_range(&self) -> Range<usize> {
        let bound = self.bound.borrow();
        let anchor = self.last_bound.get();
        if !bound.contains_key(&anchor) {
            return match (bound.keys().min(), bound.keys().max()) {
                (Some(&a), Some(&b)) if b - a < 256 => a as usize..b as usize + 1,
                _ => 0..0,
            };
        }
        let mut lo = anchor;
        while lo > 0 && bound.contains_key(&(lo - 1)) {
            lo -= 1;
        }
        let mut hi = anchor;
        while bound.contains_key(&(hi + 1)) {
            hi += 1;
        }
        lo as usize..hi as usize + 1
    }
}

/// A column view whose rows exist only as a count: the model hands out
/// index-only row objects and each cell asks the [`CellProvider`] when it is
/// bound, so the cost follows what is on screen, not the row count.
pub struct VirtualTable {
    handle: Widget,
    view: gtk4::ColumnView,
    model: RowModel,
    selection: RefCell<gtk4::SelectionModel>,
    multiple: Cell<bool>,
    state: Rc<State>,
    menu: gio::Menu,
    popover: gtk4::PopoverMenu,
}

impl std::fmt::Debug for VirtualTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualTable").finish_non_exhaustive()
    }
}

#[inherit_methods(from = "self.handle")]
impl VirtualTable {
    pub fn new(parent: impl AsContainer) -> Result<Self> {
        let model = RowModel::new();
        let state = Rc::new(State::default());
        let selection: gtk4::SelectionModel =
            gtk4::SingleSelection::new(Some(model.clone())).upcast();
        let view = gtk4::ColumnView::new(Some(selection.clone()));
        view.set_show_column_separators(true);
        view.set_reorderable(true);
        let swindow = gtk4::ScrolledWindow::new();
        swindow.set_child(Some(&view));
        let handle = Widget::new(parent, unsafe { swindow.unsafe_cast() })?;

        Self::connect_selection(&selection, &state);
        view.connect_activate({
            let state = state.clone();
            move |_, pos| {
                state
                    .action
                    .signal::<GlobalRuntime>(VirtualTableAction::Activate(pos as usize));
            }
        });
        if let Some(sorter) = view.sorter() {
            let state = state.clone();
            sorter.connect_changed(move |sorter, _| {
                if state.sorting.get() {
                    return;
                }
                let Some(sorter) = sorter.downcast_ref::<gtk4::ColumnViewSorter>() else {
                    return;
                };
                let Some(col) = sorter.primary_sort_column() else {
                    return;
                };
                if let Some(i) = state.columns.borrow().iter().position(|c| *c == col) {
                    state
                        .action
                        .signal::<GlobalRuntime>(VirtualTableAction::ColumnClick(i));
                }
            });
        }
        // Shift+F10 / the menu key: the menu at the first selected row.
        let keys = gtk4::ShortcutController::new();
        keys.add_shortcut(gtk4::Shortcut::new(
            gtk4::ShortcutTrigger::parse_string("<Shift>F10|Menu"),
            Some(gtk4::CallbackAction::new({
                let state = state.clone();
                let selection = selection.clone();
                move |_, _| {
                    let row = first_selected(&selection);
                    state.action.signal::<GlobalRuntime>(VirtualTableAction::ContextMenu(
                        row,
                        Point::new(16.0, 16.0),
                    ));
                    glib::Propagation::Stop
                }
            })),
        ));
        view.add_controller(keys);

        let menu = gio::Menu::new();
        let popover = gtk4::PopoverMenu::from_model(Some(&menu));
        popover.set_parent(&view);
        popover.set_has_arrow(false);
        popover.set_halign(gtk4::Align::Start);
        crate::menu::register_menu_popover(&popover);
        if let Some(root) = view.root()
            && let Some(window) = root.downcast_ref::<gtk4::Window>()
        {
            crate::menu::register_actions(window);
        }

        Ok(Self {
            handle,
            view,
            model,
            selection: RefCell::new(selection),
            multiple: Cell::new(false),
            state,
            menu,
            popover,
        })
    }

    fn connect_selection(selection: &gtk4::SelectionModel, state: &Rc<State>) {
        let state = state.clone();
        selection.connect_selection_changed(move |_, _, _| {
            state.select.signal::<GlobalRuntime>(());
        });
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

    pub fn set_size(&mut self, s: Size) -> Result<()>;

    pub fn tooltip(&self) -> Result<String>;

    pub fn set_tooltip(&mut self, s: impl AsRef<str>) -> Result<()>;

    pub fn set_cell_provider(&mut self, f: CellProvider) {
        *self.state.provider.borrow_mut() = Some(f);
    }

    pub fn column_count(&self) -> Result<usize> {
        Ok(self.state.columns.borrow().len())
    }

    pub fn insert_column(
        &mut self,
        i: usize,
        title: impl AsRef<str>,
        width: f64,
        align: HAlign,
    ) -> Result<()> {
        let col_index = i;
        let factory = gtk4::SignalListItemFactory::new();
        let xalign = match align {
            HAlign::Right => 1.0,
            HAlign::Center => 0.5,
            _ => 0.0,
        };
        factory.connect_setup({
            let state = self.state.clone();
            let selection = self.selection.borrow().clone();
            let view = self.view.downgrade();
            move |_, item| {
                let item = item.downcast_ref::<gtk4::ListItem>().expect("ListItem");
                let label = gtk4::Label::new(None);
                label.set_xalign(xalign);
                label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                label.set_single_line_mode(true);
                let click = gtk4::GestureClick::new();
                click.set_button(gtk4::gdk::BUTTON_SECONDARY);
                click.connect_pressed({
                    let state = state.clone();
                    let label = label.downgrade();
                    let view = view.clone();
                    let selection = selection.clone();
                    move |gesture, _, x, y| {
                        gesture.set_state(gtk4::EventSequenceState::Claimed);
                        let (Some(label), Some(view)) = (label.upgrade(), view.upgrade()) else {
                            return;
                        };
                        let row = row_of(&label);
                        if let Some(row) = row
                            && !selection.is_selected(row as u32)
                        {
                            selection.select_item(row as u32, true);
                        }
                        let p = label
                            .compute_point(&view, &gtk4::graphene::Point::new(x as f32, y as f32))
                            .unwrap_or_else(|| gtk4::graphene::Point::new(x as f32, y as f32));
                        let (vx, vy) = (p.x() as f64, p.y() as f64);
                        state.action.signal::<GlobalRuntime>(VirtualTableAction::ContextMenu(
                            row,
                            Point::new(vx, vy),
                        ));
                    }
                });
                label.add_controller(click);
                item.set_child(Some(&label));
            }
        });
        factory.connect_bind({
            let state = self.state.clone();
            move |_, item| {
                let item = item.downcast_ref::<gtk4::ListItem>().expect("ListItem");
                let (Some(obj), Some(label)) = (
                    item.item().and_downcast::<RowObject>(),
                    item.child().and_downcast::<gtk4::Label>(),
                ) else {
                    return;
                };
                let row = obj.index();
                label.set_text(&state.cell_text(row, col_index));
                unsafe { label.set_data::<u32>("winio-row", row) };
                {
                    let mut bound = state.bound.borrow_mut();
                    let cells = bound.entry(row).or_default();
                    if cells.len() <= col_index {
                        cells.resize_with(col_index + 1, glib::WeakRef::new);
                    }
                    cells[col_index].set(Some(&label));
                }
                state.last_bound.set(row);
                state.schedule_visible();
            }
        });
        factory.connect_unbind({
            let state = self.state.clone();
            move |_, item| {
                let item = item.downcast_ref::<gtk4::ListItem>().expect("ListItem");
                let Some(obj) = item.item().and_downcast::<RowObject>() else {
                    return;
                };
                let row = obj.index();
                let mut bound = state.bound.borrow_mut();
                if let Some(cells) = bound.get_mut(&row) {
                    if let Some(c) = cells.get(col_index) {
                        c.set(None);
                    }
                    if cells.iter().all(|c| c.upgrade().is_none()) {
                        bound.remove(&row);
                    }
                }
                drop(bound);
                state.schedule_visible();
            }
        });
        let column = gtk4::ColumnViewColumn::new(Some(title.as_ref()), Some(factory));
        column.set_resizable(true);
        column.set_fixed_width(width.round() as i32);
        // A sorter makes the header clickable and able to show an arrow; the
        // rows are never sorted here, the owner re-queries.
        column.set_sorter(Some(&gtk4::CustomSorter::new(|_, _| gtk4::Ordering::Equal)));
        self.view.insert_column(i as u32, &column);
        self.state.columns.borrow_mut().insert(i, column);
        Ok(())
    }

    pub fn remove_column(&mut self, i: usize) -> Result<()> {
        let mut cols = self.state.columns.borrow_mut();
        if i < cols.len() {
            let c = cols.remove(i);
            self.view.remove_column(&c);
        }
        Ok(())
    }

    pub fn column_width(&self, i: usize) -> Result<f64> {
        Ok(self
            .state
            .columns
            .borrow()
            .get(i)
            .map_or(0.0, |c| c.fixed_width() as f64))
    }

    pub fn set_column_width(&mut self, i: usize, width: f64) -> Result<()> {
        if let Some(c) = self.state.columns.borrow().get(i) {
            c.set_fixed_width(width.round() as i32);
        }
        Ok(())
    }

    pub fn set_sort_indicator(&mut self, column: usize, order: Option<bool>) -> Result<()> {
        let cols = self.state.columns.borrow();
        let Some(col) = cols.get(column) else {
            return Ok(());
        };
        self.state.sorting.set(true);
        match order {
            Some(asc) => self.view.sort_by_column(
                Some(col),
                if asc {
                    gtk4::SortType::Ascending
                } else {
                    gtk4::SortType::Descending
                },
            ),
            None => {
                let primary = self
                    .view
                    .sorter()
                    .and_downcast::<gtk4::ColumnViewSorter>()
                    .and_then(|s| s.primary_sort_column());
                if primary.as_ref() == Some(col) {
                    self.view
                        .sort_by_column(None::<&gtk4::ColumnViewColumn>, gtk4::SortType::Ascending);
                }
            }
        }
        self.state.sorting.set(false);
        Ok(())
    }

    pub fn row_count(&self) -> Result<usize> {
        Ok(self.model.n_items() as usize)
    }

    pub fn set_row_count(&mut self, n: usize) -> Result<()> {
        self.model.set_count(n as u32);
        Ok(())
    }

    pub fn invalidate_rows(&mut self, rows: Range<usize>) -> Result<()> {
        let bound = self.state.bound.borrow();
        for row in rows {
            if let Some(cells) = bound.get(&(row as u32)) {
                for (col, cell) in cells.iter().enumerate() {
                    if let Some(label) = cell.upgrade() {
                        label.set_text(&self.state.cell_text(row as u32, col));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn visible_rows(&self) -> Result<Range<usize>> {
        Ok(self.state.bound_range())
    }

    pub fn scroll_to(&mut self, row: usize) -> Result<()> {
        if row < self.row_count()? {
            self.view
                .scroll_to(row as u32, None, gtk4::ListScrollFlags::NONE, None);
        }
        Ok(())
    }

    pub fn is_multiple(&self) -> Result<bool> {
        Ok(self.multiple.get())
    }

    pub fn set_multiple(&mut self, v: bool) -> Result<()> {
        if self.multiple.replace(v) == v {
            return Ok(());
        }
        let selection: gtk4::SelectionModel = if v {
            gtk4::MultiSelection::new(Some(self.model.clone())).upcast()
        } else {
            gtk4::SingleSelection::new(Some(self.model.clone())).upcast()
        };
        Self::connect_selection(&selection, &self.state);
        self.view.set_model(Some(&selection));
        *self.selection.borrow_mut() = selection;
        Ok(())
    }

    pub fn selected_count(&self) -> Result<usize> {
        Ok(self.selection.borrow().selection().size() as usize)
    }

    pub fn selection(&self) -> Result<Vec<usize>> {
        let set = self.selection.borrow().selection();
        let mut out = Vec::with_capacity(set.size() as usize);
        if let Some((mut iter, first)) = gtk4::BitsetIter::init_first(&set) {
            out.push(first as usize);
            for v in &mut iter {
                out.push(v as usize);
            }
        }
        Ok(out)
    }

    pub fn focused_row(&self) -> Result<Option<usize>> {
        Ok(first_selected(&self.selection.borrow()))
    }

    pub fn is_selected(&self, i: usize) -> Result<bool> {
        Ok(self.selection.borrow().is_selected(i as u32))
    }

    pub fn set_selected(&mut self, i: usize, v: bool) -> Result<()> {
        let sel = self.selection.borrow();
        if v {
            sel.select_item(i as u32, !self.multiple.get());
        } else {
            sel.unselect_item(i as u32);
        }
        Ok(())
    }

    pub fn popup(&self, at: Point) -> Result<()> {
        if let Some(root) = self.view.root()
            && let Some(window) = root.downcast_ref::<gtk4::Window>()
        {
            crate::menu::register_actions(window);
        }
        let rect = gtk4::gdk::Rectangle::new(at.x as i32, at.y as i32, 1, 1);
        self.popover.set_pointing_to(Some(&rect));
        self.popover.popup();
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
        self.popover.unparent();
    }
}

fn row_of(label: &gtk4::Label) -> Option<usize> {
    unsafe { label.data::<u32>("winio-row") }.map(|p| unsafe { *p.as_ref() } as usize)
}

fn first_selected(selection: &gtk4::SelectionModel) -> Option<usize> {
    let set = selection.selection();
    (!set.is_empty()).then(|| set.minimum() as usize)
}

impl AsMenuContainer for VirtualTable {
    fn as_menu_container(&self) -> BorrowedMenuContainer<'_> {
        BorrowedMenuContainer::gtk(&self.menu)
    }
}

winio_handle::impl_as_widget!(VirtualTable, handle);

mod imp {
    use std::cell::Cell;

    use gtk4::{glib, prelude::*, subclass::prelude::*};

    #[derive(Debug, Default)]
    pub struct RowObject {
        pub index: Cell<u32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RowObject {
        type ParentType = glib::Object;
        type Type = super::RowObject;

        const NAME: &'static str = "WinioVirtualRow";
    }

    impl ObjectImpl for RowObject {}

    #[derive(Debug, Default)]
    pub struct RowModel {
        pub count: Cell<u32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RowModel {
        type Interfaces = (gtk4::gio::ListModel,);
        type ParentType = glib::Object;
        type Type = super::RowModel;

        const NAME: &'static str = "WinioVirtualRowModel";
    }

    impl ObjectImpl for RowModel {}

    impl ListModelImpl for RowModel {
        fn item_type(&self) -> glib::Type {
            super::RowObject::static_type()
        }

        fn n_items(&self) -> u32 {
            self.count.get()
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            (position < self.count.get()).then(|| super::RowObject::new(position).upcast())
        }
    }
}

glib::wrapper! {
    pub struct RowObject(ObjectSubclass<imp::RowObject>);
}

impl RowObject {
    fn new(index: u32) -> Self {
        let obj: Self = glib::Object::new();
        obj.imp().index.set(index);
        obj
    }

    fn index(&self) -> u32 {
        self.imp().index.get()
    }
}

glib::wrapper! {
    pub struct RowModel(ObjectSubclass<imp::RowModel>)
        @implements gio::ListModel;
}

impl RowModel {
    fn new() -> Self {
        glib::Object::new()
    }

    fn set_count(&self, n: u32) {
        let old = self.imp().count.replace(n);
        self.items_changed(0, old, n);
    }
}
