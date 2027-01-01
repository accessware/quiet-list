//! What screen readers are told about the list on Linux, in place of what wxWidgets tells them.
//!
//! wxWidgets describes the rows on screen by where they're drawn, so a row arriving above the selected one looks like focus moving to another row, and Orca reads it out. It also reports a row as focused whenever the current row changes, even in a window that isn't active. Here each row is an object that stays with its key wherever it moves, only what changed is sent (see `tree`), and a row is focused only while the list has keyboard focus.
//!
//! wxWidgets leaves a widget alone if its accessible object isn't one of its own, so giving the list's widget this one is enough to turn its rows off.
//!
//! An app can bring its own version of the GTK bindings, and with it another of `GLib`'s, so the two never have to agree on a type: pointers that pass between them are cast.
//!
//! Everything here runs on the UI thread: GTK, ATK and its bridge to D-Bus all work from the main loop.

use std::{
	cell::{Cell, RefCell},
	collections::HashMap,
	ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void},
	mem,
	ptr::{self, null, null_mut},
	sync::OnceLock,
};

use atk_sys::{
	ATK_ROLE_LIST, ATK_ROLE_LIST_ITEM, ATK_STATE_DEFUNCT, ATK_STATE_ENABLED, ATK_STATE_FOCUSABLE, ATK_STATE_FOCUSED,
	ATK_STATE_SELECTABLE, ATK_STATE_SELECTED, ATK_STATE_SENSITIVE, ATK_STATE_SHOWING, ATK_STATE_VISIBLE, ATK_XY_SCREEN,
	ATK_XY_WINDOW, AtkAttribute, AtkAttributeSet, AtkComponent, AtkComponentIface, AtkCoordType, AtkObject,
	AtkObjectClass, AtkState, AtkStateSet, AtkStateType, atk_component_get_extents, atk_component_get_type,
	atk_object_get_type, atk_object_initialize, atk_object_notify_state_change, atk_object_set_name,
	atk_object_set_role, atk_state_set_add_state,
};
use glib_sys::{GFALSE, GType, g_malloc0, g_slist_prepend, g_strdup, gboolean, gpointer};
use gobject_sys::{
	GClosure, GInterfaceInfo, GObject, GObjectClass, GTypeInfo, GTypeInstance, g_object_get_data, g_object_new,
	g_object_notify, g_object_ref, g_object_set_data, g_object_set_data_full, g_object_unref, g_signal_connect_data,
	g_signal_emit_by_name, g_type_add_interface_static, g_type_class_peek_parent, g_type_query, g_type_register_static,
};
use gtk_sys::{
	GtkAccessible, GtkWidget, GtkWidgetAccessible, GtkWidgetClass, gtk_accessible_get_widget,
	gtk_accessible_set_widget, gtk_widget_accessible_get_type, gtk_widget_get_mapped, gtk_widget_get_visible,
	gtk_widget_has_focus,
};

use crate::tree::Update;

/// Where the list's accessible object is kept on its widget.
const KEY: &CStr = c"quiet-list-accessible";
/// Where GTK looks on a widget's accessible object for the part of it that has focus, to report that instead of the whole widget.
const FOCUS_KEY: &CStr = c"gail-focus-object";

/// A row's rectangle in the list's window: left, top, width and height.
pub type Extents = (i32, i32, i32, i32);

type FindRow = Box<dyn Fn(usize) -> Extents>;
type GetAccessible = unsafe extern "C" fn(*mut GtkWidget) -> *mut AtkObject;

#[repr(C)]
struct ListObject {
	parent: GtkWidgetAccessible,
	/// Made with the object and freed with it.
	shared: *mut Shared,
}

struct Shared {
	/// The rows in the tree, in order. Each is a reference this list owns.
	rows: RefCell<Vec<*mut RowObject>>,
	/// How many rows the whole list has.
	len: Cell<usize>,
	/// The row keyboard focus is on whenever the list has it, or null if there's no such row.
	current: Cell<*mut RowObject>,
	extents: RefCell<Option<FindRow>>,
}

#[repr(C)]
struct RowObject {
	parent: AtkObject,
	/// The list the row is in, or null once it's gone: a screen reader can hold on to a row for longer than the list does.
	list: *mut ListObject,
	id: u64,
	index: usize,
	selected: bool,
}

/// The screen reader's view of one list.
pub struct Accessible {
	list: *mut ListObject,
	rows: RefCell<HashMap<u64, *mut RowObject>>,
	/// What screen readers were last told has focus, if it's anything in this list.
	focused: Cell<*mut AtkObject>,
	/// A row that was removed while it had focus, or null. It can still be asked about until the next update: Orca looks for what it has in common with the row focus went to, and reads the list out again as if the user had just come to it if there's nothing.
	leaving: Cell<*mut RowObject>,
}

impl Accessible {
	/// Takes over from wxWidgets in describing `widget`, a GTK widget. `extents` finds a row on screen, and `focus_changed` runs when keyboard focus reaches or leaves the widget.
	///
	/// # Safety
	///
	/// `widget` must be a live `GtkWidget`, and this must be the UI thread.
	pub unsafe fn install(
		widget: *mut c_void,
		name: &str,
		extents: impl Fn(usize) -> Extents + 'static,
		focus_changed: impl Fn() + 'static,
	) -> Self {
		let widget = widget.cast::<GtkWidget>();
		unsafe {
			let list = g_object_new(list_type(), null::<c_char>()).cast::<ListObject>();
			*(*(*list).shared).extents.borrow_mut() = Some(Box::new(extents));
			g_object_set_data_full(widget.cast(), KEY.as_ptr(), list.cast(), Some(g_object_unref_data));
			redirect(widget);
			gtk_accessible_set_widget(list.cast(), widget);
			atk_object_initialize(list.cast(), widget.cast());
			atk_object_set_role(list.cast(), ATK_ROLE_LIST);
			connect(widget, c"destroy", Box::new(move || gtk_accessible_set_widget(list.cast(), null_mut())));
			// Not "focus-out-event": wxWidgets handles that one without passing it on.
			connect_notify(widget, c"notify::has-focus", Box::new(focus_changed));
			// Kept for as long as this is, since the widget can be destroyed first.
			g_object_ref(list.cast());
			let accessible =
				Self { list, rows: RefCell::default(), focused: Cell::new(null_mut()), leaving: Cell::new(null_mut()) };
			accessible.set_name(name);
			accessible
		}
	}

	pub fn set_name(&self, name: &str) {
		unsafe { set_name(self.list.cast(), name) };
	}

	/// The widget, unless it's been destroyed.
	fn widget(&self) -> Option<*mut GtkWidget> {
		let widget = unsafe { gtk_accessible_get_widget(self.list.cast()) };
		(!widget.is_null()).then_some(widget)
	}

	/// Whether the list has keyboard focus, which it doesn't in a window that isn't active.
	pub fn has_focus(&self) -> bool {
		self.widget().is_some_and(|widget| unsafe { gtk_widget_has_focus(widget) } != GFALSE)
	}

	/// Tells screen readers what changed. The rows in `update` start at position `start` in a list of `len`, and `selected` is the selected row's position.
	pub fn apply(&self, update: Update, start: usize, len: usize, selected: Option<usize>) {
		if self.widget().is_none() {
			return;
		}
		// No borrow is held while a signal is sent, since whatever hears it may ask for the rows.
		unsafe {
			self.release_leaving();
			let shared = shared(self.list.cast());
			shared.len.set(len);
			let mut changed: HashMap<u64, String> = update.rows.into_iter().map(|row| (row.id, row.label)).collect();
			let old = shared.rows.borrow().clone();
			let mut added = Vec::new();
			let mut reselected = Vec::new();
			let mut renamed = Vec::new();
			let mut rows = Vec::with_capacity(update.children.len());
			for (offset, id) in update.children.into_iter().enumerate() {
				let index = start + offset;
				let label = changed.remove(&id);
				let existing = self.rows.borrow().get(&id).copied();
				let row = existing.unwrap_or_else(|| {
					let row = self.new_row(id);
					added.push((offset, row));
					row
				});
				(*row).index = index;
				let is_selected = selected == Some(index);
				if mem::replace(&mut (*row).selected, is_selected) != is_selected && existing.is_some() {
					reselected.push((row, is_selected));
				}
				if let Some(label) = label {
					renamed.push((row, label));
				}
				rows.push(row);
			}
			let current = self.rows.borrow().get(&update.focus).copied().unwrap_or(null_mut());
			shared.rows.borrow_mut().clone_from(&rows);
			for (row, label) in renamed {
				set_name(row.cast(), &label);
			}
			for (offset, row) in added {
				g_object_notify(row.cast(), c"accessible-parent".as_ptr());
				self.children_changed(c"children-changed::add", offset, row);
			}
			for (row, is_selected) in reselected {
				notify_state(row.cast(), ATK_STATE_SELECTED, is_selected);
			}
			shared.current.set(current);
			g_object_set_data(self.list.cast(), FOCUS_KEY.as_ptr(), current.cast());
			let left = self.sync_focus();
			// Rows go last, so focus has left a row by the time it does.
			for (offset, row) in old.into_iter().enumerate().rev() {
				if !rows.contains(&row) {
					self.rows.borrow_mut().remove(&(*row).id);
					self.children_changed(c"children-changed::remove", offset, row);
					if row.cast() == left {
						self.leaving.set(row);
					} else {
						release(row);
					}
				}
			}
		}
	}

	/// Says where focus is now, if that's changed since screen readers were last told, and returns what it left.
	fn sync_focus(&self) -> *mut AtkObject {
		let current = unsafe { shared(self.list.cast()) }.current.get();
		let now = match (self.has_focus(), current.is_null()) {
			(false, _) => null_mut(),
			(true, false) => current.cast(),
			(true, true) => self.list.cast(),
		};
		let before = self.focused.replace(now);
		if before == now {
			return null_mut();
		}
		unsafe {
			if !before.is_null() {
				notify_state(before, ATK_STATE_FOCUSED, false);
			}
			if !now.is_null() {
				notify_state(now, ATK_STATE_FOCUSED, true);
			}
		}
		before
	}

	fn release_leaving(&self) {
		let row = self.leaving.replace(null_mut());
		if !row.is_null() {
			unsafe { release(row) };
		}
	}

	fn new_row(&self, id: u64) -> *mut RowObject {
		unsafe {
			let row = g_object_new(row_type(), null::<c_char>()).cast::<RowObject>();
			atk_object_set_role(row.cast(), ATK_ROLE_LIST_ITEM);
			(*row).list = self.list;
			(*row).id = id;
			self.rows.borrow_mut().insert(id, row);
			row
		}
	}

	unsafe fn children_changed(&self, signal: &CStr, offset: usize, row: *mut RowObject) {
		let offset = c_uint::try_from(offset).unwrap_or(c_uint::MAX);
		unsafe { g_signal_emit_by_name(self.list.cast(), signal.as_ptr(), offset, row, null::<c_void>()) };
	}
}

impl Drop for Accessible {
	fn drop(&mut self) {
		self.release_leaving();
		unsafe { g_object_unref(self.list.cast()) };
	}
}

/// Lets go of a row that's been removed from its list.
unsafe fn release(row: *mut RowObject) {
	unsafe {
		(*row).list = null_mut();
		g_object_notify(row.cast(), c"accessible-parent".as_ptr());
		g_object_unref(row.cast());
	}
}

/// Makes GTK ask for the accessible object kept on a widget, if it has one. The function is shared by every widget of the same type, so the rest still get the one they would have had.
unsafe fn redirect(widget: *mut GtkWidget) {
	unsafe {
		let class = (*widget.cast::<GTypeInstance>()).g_class.cast::<GtkWidgetClass>();
		if let Some(original) = (*class).get_accessible
			&& !ptr::fn_addr_eq(original, get_accessible as GetAccessible)
		{
			ORIGINAL.get_or_init(|| original);
			(*class).get_accessible = Some(get_accessible);
		}
	}
}

static ORIGINAL: OnceLock<GetAccessible> = OnceLock::new();

unsafe extern "C" fn get_accessible(widget: *mut GtkWidget) -> *mut AtkObject {
	unsafe {
		let own = g_object_get_data(widget.cast(), KEY.as_ptr());
		if own.is_null() { ORIGINAL.get().map_or(null_mut(), |original| original(widget)) } else { own.cast() }
	}
}

type Handler = Box<dyn Fn()>;

unsafe fn connect(widget: *mut GtkWidget, signal: &CStr, handler: Handler) {
	unsafe extern "C" fn call(_: *mut GtkWidget, handler: gpointer) {
		unsafe { (*handler.cast::<Handler>())() };
	}
	unsafe { connect_raw(widget, signal, call as *const (), handler) };
}

unsafe fn connect_notify(widget: *mut GtkWidget, signal: &CStr, handler: Handler) {
	unsafe extern "C" fn call(_: *mut GtkWidget, _: gpointer, handler: gpointer) {
		unsafe { (*handler.cast::<Handler>())() };
	}
	unsafe { connect_raw(widget, signal, call as *const (), handler) };
}

unsafe fn connect_raw(widget: *mut GtkWidget, signal: &CStr, call: *const (), handler: Handler) -> c_ulong {
	unsafe extern "C" fn free(handler: gpointer, _: *mut GClosure) {
		drop(unsafe { Box::from_raw(handler.cast::<Handler>()) });
	}
	unsafe {
		let call = mem::transmute::<*const (), unsafe extern "C" fn()>(call);
		let handler = Box::into_raw(Box::new(handler));
		g_signal_connect_data(widget.cast(), signal.as_ptr(), Some(call), handler.cast(), Some(free), 0)
	}
}

unsafe extern "C" fn g_object_unref_data(object: gpointer) {
	unsafe { g_object_unref(object.cast()) };
}

unsafe fn notify_state(object: *mut AtkObject, state: AtkStateType, on: bool) {
	unsafe { atk_object_notify_state_change(object, AtkState::try_from(state).unwrap_or(0), gboolean::from(on)) };
}

unsafe fn set_name(object: *mut AtkObject, name: &str) {
	let name = CString::new(name.replace('\0', " ")).unwrap_or_default();
	unsafe { atk_object_set_name(object, name.as_ptr()) };
}

/// Adds the attributes ARIA uses for a position in a list, since only some of the rows are in the tree.
unsafe fn add_attribute(attributes: *mut AtkAttributeSet, name: &CStr, value: usize) -> *mut AtkAttributeSet {
	let value = CString::new(value.to_string()).unwrap_or_default();
	unsafe {
		let attribute = g_malloc0(size_of::<AtkAttribute>()).cast::<AtkAttribute>();
		(*attribute).name = g_strdup(name.as_ptr());
		(*attribute).value = g_strdup(value.as_ptr());
		g_slist_prepend(attributes.cast(), attribute.cast()).cast()
	}
}

/// A type named `name` after `parent`, whose objects are an `I` and whose class is the same as its parent's.
unsafe fn register<I>(
	parent: GType,
	name: &CStr,
	class_init: unsafe extern "C" fn(gpointer, gpointer),
	instance_init: Option<unsafe extern "C" fn(*mut GTypeInstance, gpointer)>,
) -> GType {
	unsafe {
		let mut query = mem::zeroed();
		g_type_query(parent, &raw mut query);
		let info = GTypeInfo {
			class_size: u16::try_from(query.class_size).unwrap_or(u16::MAX),
			base_init: None,
			base_finalize: None,
			class_init: Some(class_init),
			class_finalize: None,
			class_data: null(),
			instance_size: u16::try_from(size_of::<I>()).unwrap_or(u16::MAX),
			n_preallocs: 0,
			instance_init,
			value_table: null(),
		};
		g_type_register_static(parent, name.as_ptr(), &raw const info, 0)
	}
}

/// The parent class of the type whose class is `class`, for passing calls on to.
unsafe fn parent_class(class: gpointer) -> &'static AtkObjectClass {
	unsafe { &*g_type_class_peek_parent(class).cast::<AtkObjectClass>() }
}

// A class is never freed once it's been used, so its parent can be kept as a reference.
struct Parent(&'static AtkObjectClass);
unsafe impl Send for Parent {}
unsafe impl Sync for Parent {}

static LIST_PARENT: OnceLock<Parent> = OnceLock::new();
static ROW_PARENT: OnceLock<Parent> = OnceLock::new();

fn list_type() -> GType {
	static TYPE: OnceLock<GType> = OnceLock::new();
	*TYPE.get_or_init(|| unsafe {
		register::<ListObject>(
			gtk_widget_accessible_get_type(),
			c"QuietListAccessible",
			list_class_init,
			Some(list_init),
		)
	})
}

unsafe extern "C" fn list_class_init(class: gpointer, _: gpointer) {
	unsafe {
		LIST_PARENT.get_or_init(|| Parent(parent_class(class)));
		(*class.cast::<GObjectClass>()).finalize = Some(list_finalize);
		let class = &mut *class.cast::<AtkObjectClass>();
		class.get_n_children = Some(list_n_children);
		class.ref_child = Some(list_ref_child);
		class.get_attributes = Some(list_attributes);
		class.focus_event = Some(list_focus_event);
	}
}

unsafe extern "C" fn list_init(list: *mut GTypeInstance, _: gpointer) {
	let shared = Shared {
		rows: RefCell::default(),
		len: Cell::new(0),
		current: Cell::new(null_mut()),
		extents: RefCell::new(None),
	};
	unsafe { (*list.cast::<ListObject>()).shared = Box::into_raw(Box::new(shared)) };
}

unsafe extern "C" fn list_finalize(object: *mut GObject) {
	unsafe {
		let shared = Box::from_raw((*object.cast::<ListObject>()).shared);
		for row in shared.rows.take() {
			(*row).list = null_mut();
			g_object_unref(row.cast());
		}
		drop(shared);
		if let Some(finalize) = LIST_PARENT.get().and_then(|parent| parent.0.parent.finalize) {
			finalize(object.cast());
		}
	}
}

unsafe fn shared<'a>(list: *mut AtkObject) -> &'a Shared {
	unsafe { &*(*list.cast::<ListObject>()).shared }
}

unsafe extern "C" fn list_n_children(list: *mut AtkObject) -> c_int {
	unsafe { c_int::try_from(shared(list).rows.borrow().len()).unwrap_or(c_int::MAX) }
}

unsafe extern "C" fn list_ref_child(list: *mut AtkObject, index: c_int) -> *mut AtkObject {
	unsafe {
		let row = usize::try_from(index).ok().and_then(|index| shared(list).rows.borrow().get(index).copied());
		row.map_or(null_mut(), |row| g_object_ref(row.cast()).cast())
	}
}

unsafe extern "C" fn list_attributes(list: *mut AtkObject) -> *mut AtkAttributeSet {
	unsafe {
		let attributes = LIST_PARENT.get().and_then(|parent| parent.0.get_attributes);
		let attributes = attributes.map_or(null_mut(), |attributes| attributes(list));
		add_attribute(attributes, c"setsize", shared(list).len.get())
	}
}

/// GTK would say the list itself has focus here. `Accessible::sync_focus` says which row does instead.
const unsafe extern "C" fn list_focus_event(_: *mut AtkObject, _: gboolean) {}

fn row_type() -> GType {
	static TYPE: OnceLock<GType> = OnceLock::new();
	*TYPE.get_or_init(|| unsafe {
		let row = register::<RowObject>(atk_object_get_type(), c"QuietListRowAccessible", row_class_init, None);
		let component = GInterfaceInfo {
			interface_init: Some(row_component_init),
			interface_finalize: None,
			interface_data: null_mut(),
		};
		g_type_add_interface_static(row, atk_component_get_type(), &raw const component);
		row
	})
}

unsafe extern "C" fn row_class_init(class: gpointer, _: gpointer) {
	unsafe {
		ROW_PARENT.get_or_init(|| Parent(parent_class(class)));
		let class = &mut *class.cast::<AtkObjectClass>();
		class.get_parent = Some(row_parent);
		class.get_index_in_parent = Some(row_index_in_parent);
		class.ref_state_set = Some(row_states);
		class.get_attributes = Some(row_attributes);
	}
}

unsafe extern "C" fn row_component_init(iface: gpointer, _: gpointer) {
	unsafe { (*iface.cast::<AtkComponentIface>()).get_extents = Some(row_extents) };
}

unsafe extern "C" fn row_parent(row: *mut AtkObject) -> *mut AtkObject {
	unsafe { (*row.cast::<RowObject>()).list.cast() }
}

unsafe extern "C" fn row_index_in_parent(row: *mut AtkObject) -> c_int {
	unsafe {
		let list = (*row.cast::<RowObject>()).list;
		if list.is_null() {
			return -1;
		}
		let position = shared(list.cast()).rows.borrow().iter().position(|&candidate| candidate.cast() == row);
		position.and_then(|position| c_int::try_from(position).ok()).unwrap_or(-1)
	}
}

/// The widget of the list `row` is in, if they're both still there.
unsafe fn row_widget(row: *mut AtkObject) -> Option<*mut GtkWidget> {
	unsafe {
		let list = (*row.cast::<RowObject>()).list;
		if list.is_null() {
			return None;
		}
		let widget = gtk_accessible_get_widget(list.cast::<GtkAccessible>());
		(!widget.is_null()).then_some(widget)
	}
}

unsafe extern "C" fn row_states(row: *mut AtkObject) -> *mut AtkStateSet {
	unsafe {
		let Some(states) = ROW_PARENT.get().and_then(|parent| parent.0.ref_state_set).map(|states| states(row)) else {
			return null_mut();
		};
		let Some(widget) = row_widget(row) else {
			atk_state_set_add_state(states, ATK_STATE_DEFUNCT);
			return states;
		};
		for state in [ATK_STATE_ENABLED, ATK_STATE_SENSITIVE, ATK_STATE_SELECTABLE, ATK_STATE_FOCUSABLE] {
			atk_state_set_add_state(states, state);
		}
		if gtk_widget_get_visible(widget) != GFALSE {
			atk_state_set_add_state(states, ATK_STATE_VISIBLE);
			if gtk_widget_get_mapped(widget) != GFALSE {
				atk_state_set_add_state(states, ATK_STATE_SHOWING);
			}
		}
		let object = row.cast::<RowObject>();
		if (*object).selected {
			atk_state_set_add_state(states, ATK_STATE_SELECTED);
		}
		if shared((*object).list.cast()).current.get() == object && gtk_widget_has_focus(widget) != GFALSE {
			atk_state_set_add_state(states, ATK_STATE_FOCUSED);
		}
		states
	}
}

unsafe extern "C" fn row_attributes(row: *mut AtkObject) -> *mut AtkAttributeSet {
	unsafe {
		let object = &*row.cast::<RowObject>();
		let attributes = ROW_PARENT.get().and_then(|parent| parent.0.get_attributes);
		let attributes = attributes.map_or(null_mut(), |attributes| attributes(row));
		if object.list.is_null() {
			return attributes;
		}
		let attributes = add_attribute(attributes, c"posinset", object.index + 1);
		add_attribute(attributes, c"setsize", shared(object.list.cast()).len.get())
	}
}

unsafe extern "C" fn row_extents(
	row: *mut AtkComponent,
	x: *mut c_int,
	y: *mut c_int,
	width: *mut c_int,
	height: *mut c_int,
	relative_to: AtkCoordType,
) {
	unsafe {
		let object = &*row.cast::<RowObject>();
		(*x, *y, *width, *height) = (c_int::MIN, c_int::MIN, 0, 0);
		if row_widget(row.cast()).is_none() {
			return;
		}
		let Some((left, top, wide, high)) =
			shared(object.list.cast()).extents.borrow().as_ref().map(|find| find(object.index))
		else {
			return;
		};
		let (mut from_left, mut from_top) = (0, 0);
		if relative_to == ATK_XY_SCREEN || relative_to == ATK_XY_WINDOW {
			let (mut list_width, mut list_height) = (0, 0);
			atk_component_get_extents(
				object.list.cast(),
				&raw mut from_left,
				&raw mut from_top,
				&raw mut list_width,
				&raw mut list_height,
				relative_to,
			);
		}
		(*x, *y, *width, *height) = (from_left + left, from_top + top, wide, high);
	}
}
