use std::{
    ffi::{CStr, c_void},
    io, mem, ptr, slice,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
};

use minhook::MinHook;

use crate::{
    appearance::{NameTable, NativeOpcode},
    image::Image,
    signatures::{relative_target, unique},
};

const OUTER: usize = 0x40;
const CLASS: usize = 0x50;
const SUPER: usize = 0x78;
const CHILDREN: usize = 0x80;
const FIELD_NEXT: usize = 0x60;
const SCRIPT: usize = 0x8c;
const SCRIPT_LEN: usize = 0x94;
const FRAME_NODE: usize = 0x14;
const FRAME_CODE: usize = 0x24;
const FRAME_LOCALS: usize = 0x2c;
const EX_LET: usize = 0x0f;
const EX_INSTANCE_VARIABLE: u8 = 0x01;
const PROPERTY_OFFSET: usize = 0x8c;
const PARAM_SIZE: usize = 0xe2;
const NEWS_SCRIPT_LEN: usize = 2298;
const NEWS_BUTTON_LOCAL: usize = 0x10;
const VAULT_TAB: i32 = 3;
const OPTIONS_TAB: i32 = 6;
const EXIT_TAB: i32 = 7;
const HIDDEN_TAB_COUNT: i32 = OPTIONS_TAB - VAULT_TAB;
const VISIBLE_TAB_COUNT: i32 = EXIT_TAB + 1 - HIDDEN_TAB_COUNT;

type Object = *mut u8;
type ProcessEvent = unsafe extern "system" fn(Object, Object, *mut c_void, *mut c_void);
type StartMovie = unsafe extern "system" fn(Object, i32) -> i32;

struct Hooks {
    names: usize,
    objects: usize,
    world: usize,
    assign: NativeOpcode,
    process_event: ProcessEvent,
    start_movie: StartMovie,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();
static TABS_COMPACTED: AtomicBool = AtomicBool::new(false);

unsafe fn field<T: Copy>(object: Object, offset: usize) -> T {
    unsafe { object.add(offset).cast::<T>().read_unaligned() }
}

fn news_return(script: &[u8], code: usize) -> Option<usize> {
    // Resolve GetObject("whatsNewButton") before jumping past the carousel data binding.
    (code == 1
        && script.len() == NEWS_SCRIPT_LEN
        && script.starts_with(&[0x0f, 0x00])
        && script.get(0x13..0x25) == Some(b"\x1fwhatsNewButton\0\x4a\x16")
        && script.ends_with(&[0x04, 0x0b, 0x53]))
    .then_some(NEWS_SCRIPT_LEN - 3)
}

unsafe extern "system" fn assign(object: *mut c_void, frame: *mut c_void, result: *mut c_void) {
    let hooks = HOOKS.get().expect("UI hooks initialized before use");
    let frame = frame.cast::<u8>();
    let node: Object = unsafe { field(frame, FRAME_NODE) };
    if !node.is_null() && unsafe { hooks.compact_menu_tabs(node, frame, object, result) } {
        return;
    }
    if !node.is_null()
        && unsafe { field::<i32>(node, SCRIPT_LEN) } == NEWS_SCRIPT_LEN as i32
        && unsafe { hooks.named(node, c"SetWhatsNewItems") }
        && unsafe { hooks.owned_by(node, c"KFGFxStartGameContainer_FindGame", c"KFGame") }
    {
        let script: Object = unsafe { field(node, SCRIPT) };
        let code: Object = unsafe { field(frame, FRAME_CODE) };
        let locals: Object = unsafe { field(frame, FRAME_LOCALS) };
        if !locals.is_null()
            && !script.is_null()
            && let Some(offset) = (code as usize).checked_sub(script as usize)
            && let Some(next) = news_return(
                unsafe { slice::from_raw_parts(script, NEWS_SCRIPT_LEN) },
                offset,
            )
        {
            unsafe { (hooks.assign)(object, frame.cast(), result) };
            let button: Object = unsafe { field(locals, NEWS_BUTTON_LOCAL) };
            if unsafe { hooks.hide_widget(button) } {
                unsafe {
                    frame
                        .add(FRAME_CODE)
                        .cast::<Object>()
                        .write_unaligned(script.add(next));
                }
            }
            return;
        }
    }
    unsafe { (hooks.assign)(object, frame.cast(), result) };
}

#[repr(C, packed(4))]
struct ArrayElement {
    index: i32,
    object: Object,
}

#[repr(C, packed(4))]
struct GetArrayElement {
    argument: ArrayElement,
    value: Object,
}

#[repr(C, packed(4))]
struct ArrayLength {
    text: *const u16,
    count: i32,
    capacity: i32,
    value: i32,
}

fn selected_tab(menu: i32) -> i32 {
    if (VAULT_TAB..OPTIONS_TAB).contains(&menu) {
        0
    } else if (OPTIONS_TAB..=EXIT_TAB).contains(&menu) {
        menu - HIDDEN_TAB_COUNT
    } else {
        menu
    }
}

fn menu_at_tab(tab: i32) -> i32 {
    if (VAULT_TAB..VISIBLE_TAB_COUNT).contains(&tab) {
        tab + HIDDEN_TAB_COUNT
    } else {
        tab
    }
}

impl Hooks {
    unsafe fn hide_widget(&self, widget: Object) -> bool {
        if widget.is_null() {
            return false;
        }
        let Some(set_visible) =
            (unsafe { self.stock_function(field(widget, CLASS), c"SetVisible") })
        else {
            return false;
        };
        if !unsafe { self.owned_by(set_visible, c"GFxObject", c"GFxUI") }
            || unsafe { field::<u16>(set_visible, PARAM_SIZE) } != 4
        {
            return false;
        }
        let mut visible = 0u32;
        unsafe {
            (self.process_event)(
                widget,
                set_visible,
                ptr::from_mut(&mut visible).cast(),
                ptr::null_mut(),
            )
        };
        true
    }

    unsafe fn widget_to_hide(
        &self,
        object: Object,
        function: Object,
        params: *mut c_void,
    ) -> Option<Object> {
        // The objectives widget makes itself visible on its first timer tick.
        // Apply visibility after its normal update and leave goal tracking active.
        if unsafe { self.named(function, c"UpdateMissionObjectiveState") }
            && unsafe { self.owned_by(function, c"KFGFxMissionObjectivesContainer", c"KFGame") }
            && unsafe { self.main_menu() }
        {
            return Some(object);
        }
        if !unsafe { self.named(function, c"WidgetInitialized") }
            || params.is_null()
            || unsafe { field::<u16>(function, PARAM_SIZE) } != 28
            || !unsafe { self.main_menu() }
        {
            return None;
        }
        let name = unsafe { field::<i32>(params.cast(), 0) };
        let names = unsafe { &*(self.names as *const NameTable) };
        if unsafe {
            (names.matches_index(name, c"BackendStatusIndicatorWidget")
                && self.owned_by(function, c"KFGFxMoviePlayer_Manager", c"KFGame"))
                || (names.matches_index(name, c"missionObjectivesContainerMC")
                    && self.owned_by(function, c"KFGFxMenu_StartGame", c"KFGame"))
        } {
            return Some(unsafe { field(params.cast(), 0x10) });
        }
        None
    }

    unsafe fn main_menu(&self) -> bool {
        let world = unsafe { (self.world as *const Object).read() };
        !world.is_null() && unsafe { self.named(field(world, OUTER), c"kfmainmenu") }
    }

    unsafe fn compact_menu_tabs(
        &self,
        node: Object,
        frame: Object,
        object: *mut c_void,
        result: *mut c_void,
    ) -> bool {
        if !unsafe { self.named(node, c"UpdateMenu") }
            || !unsafe { self.owned_by(node, c"KFGFxWidget_MenuBar", c"KFGame") }
            || !unsafe { self.main_menu() }
        {
            return false;
        }

        let code: Object = unsafe { field(frame, FRAME_CODE) };
        if code.is_null()
            || unsafe { code.read() } != EX_INSTANCE_VARIABLE
            || !unsafe { self.named(field(code, 1), c"SaveCurrentMenuIndex") }
        {
            return false;
        }

        // At this assignment, all eight entries exist and the original menu
        // index is still needed by the game's SaveCurrentMenuIndex field.
        unsafe { (self.assign)(object, frame.cast(), result) };
        TABS_COMPACTED.store(false, Ordering::Relaxed);
        let locals: Object = unsafe { field(frame, FRAME_LOCALS) };
        if !locals.is_null()
            && let Some(data) =
                unsafe { self.local_offset(node, c"DataProvider", c"ObjectProperty") }
            && let Some(selection) =
                unsafe { self.local_offset(node, c"CurrentMenuIndex", c"ByteProperty") }
            && unsafe { self.remove_hidden_tabs(field(locals, data)) }
        {
            let selection = unsafe { locals.add(selection) };
            let menu = unsafe { selection.read() };
            unsafe { selection.write(selected_tab(i32::from(menu)) as u8) };
            TABS_COMPACTED.store(true, Ordering::Relaxed);
        }
        true
    }

    unsafe fn local_offset(&self, node: Object, name: &CStr, kind: &CStr) -> Option<usize> {
        let mut child: Object = unsafe { field(node, CHILDREN) };
        while !child.is_null() {
            if unsafe { self.named(child, name) && self.named(field(child, CLASS), kind) } {
                let offset = unsafe { field::<i32>(child, PROPERTY_OFFSET) };
                return (0..256).contains(&offset).then_some(offset as usize);
            }
            child = unsafe { field(child, FIELD_NEXT) };
        }
        None
    }

    unsafe fn remove_hidden_tabs(&self, provider: Object) -> bool {
        if provider.is_null() {
            return false;
        }
        let class: Object = unsafe { field(provider, CLASS) };
        let function = |name, size| {
            unsafe { self.stock_function(class, name) }.filter(|&function| unsafe {
                self.owned_by(function, c"GFxObject", c"GFxUI")
                    && field::<u16>(function, PARAM_SIZE) as usize == size
            })
        };
        let Some(get_int) = function(c"GetInt", mem::size_of::<ArrayLength>()) else {
            return false;
        };
        let Some(set_int) = function(c"SetInt", mem::size_of::<ArrayLength>()) else {
            return false;
        };
        let Some(get_element) = function(c"GetElementObject", mem::size_of::<GetArrayElement>())
        else {
            return false;
        };
        let Some(set_element) = function(c"SetElementObject", mem::size_of::<ArrayElement>())
        else {
            return false;
        };

        let length = [
            b'l' as u16,
            b'e' as u16,
            b'n' as u16,
            b'g' as u16,
            b't' as u16,
            b'h' as u16,
            0,
        ];
        let mut args = ArrayLength {
            text: length.as_ptr(),
            count: 7,
            capacity: 7,
            value: 0,
        };
        let invoke = |function, params| unsafe {
            (self.process_event)(provider, function, params, ptr::null_mut())
        };
        invoke(get_int, ptr::from_mut(&mut args).cast());
        if args.value != EXIT_TAB + 1 {
            return false;
        }

        let get_entry = |index| {
            let mut args = GetArrayElement {
                argument: ArrayElement {
                    index,
                    object: class,
                },
                value: ptr::null_mut(),
            };
            invoke(get_element, ptr::from_mut(&mut args).cast());
            args.value
        };
        let options = get_entry(OPTIONS_TAB);
        let exit = get_entry(EXIT_TAB);
        if options.is_null() || exit.is_null() {
            return false;
        }

        args.value = VISIBLE_TAB_COUNT;
        invoke(set_int, ptr::from_mut(&mut args).cast());
        args.value = 0;
        invoke(get_int, ptr::from_mut(&mut args).cast());
        if args.value != VISIBLE_TAB_COUNT {
            return false;
        }
        for (index, object) in [(VAULT_TAB, options), (VAULT_TAB + 1, exit)] {
            let mut args = ArrayElement { index, object };
            invoke(set_element, ptr::from_mut(&mut args).cast());
        }
        true
    }

    unsafe fn named(&self, object: Object, name: &CStr) -> bool {
        unsafe { (&*(self.names as *const NameTable)).matches(object, name) }
    }

    unsafe fn owned_by(&self, object: Object, name: &CStr, package: &CStr) -> bool {
        let owner = unsafe { field(object, OUTER) };
        unsafe { self.named(owner, name) && self.named(field(owner, OUTER), package) }
    }

    unsafe fn remote_client(&self) -> bool {
        // WorldInfo.GetWorldInfo reads the first actor of GWorld.PersistentLevel.
        let world = unsafe { (self.world as *const Object).read() };
        if world.is_null() {
            return false;
        }
        let level: Object = unsafe { field(world, 0x80) };
        if level.is_null() || unsafe { field::<i32>(level, 0x68) } <= 0 {
            return false;
        }
        let actors: *const Object = unsafe { field(level, 0x60) };
        if actors.is_null() {
            return false;
        }
        let info = unsafe { actors.read() };
        // WorldInfo.NetMode == NM_Client.
        !info.is_null() && unsafe { field::<u8>(info, 0x664) } == 3
    }

    unsafe fn stock_class(&self, class: Object) -> bool {
        let package = unsafe { field(class, OUTER) };
        [c"Core", c"Engine", c"GFxUI", c"KFGame", c"KFGameContent"]
            .iter()
            .any(|name| unsafe { self.named(package, name) })
    }

    unsafe fn find_stock_class(&self, name: &CStr, package: &CStr) -> Option<Object> {
        let table = self.objects as Object;
        let entries: *const Object = unsafe { field(table, 0) };
        let count: i32 = unsafe { field(table, 8) };
        if entries.is_null() || !(1..=2_000_000).contains(&count) {
            return None;
        }
        unsafe { slice::from_raw_parts(entries, count as usize) }
            .iter()
            .copied()
            .find(|&object| unsafe {
                self.named(object, name)
                    && self.named(field(object, OUTER), package)
                    && self.named(field(object, CLASS), c"Class")
            })
    }

    unsafe fn stock_function(&self, mut class: Object, name: &CStr) -> Option<Object> {
        for _ in 0..64 {
            if class.is_null() {
                break;
            }
            if unsafe { self.stock_class(class) } {
                let mut child: Object = unsafe { field(class, CHILDREN) };
                while !child.is_null() {
                    if unsafe {
                        self.named(child, name) && self.named(field(child, CLASS), c"Function")
                    } {
                        return Some(child);
                    }
                    child = unsafe { field(child, FIELD_NEXT) };
                }
            }
            class = unsafe { field(class, SUPER) };
        }
        None
    }

    unsafe fn stock_replacement(&self, mut class: Object, ui: Replacement) -> Option<Object> {
        let (name, package) = match ui {
            Replacement::Hud => (c"KFGFxHudWrapper", c"KFGame"),
            Replacement::FrontEnd => (c"KFGFxMoviePlayer_Manager", c"KFGame"),
            Replacement::SecondaryHud => return Some(ptr::null_mut()),
        };
        // Prefer a stock parent so Versus retains its own HUD and menu classes.
        for _ in 0..64 {
            if class.is_null() {
                break;
            }
            if unsafe { self.stock_class(class) } {
                let is_replacement = match ui {
                    Replacement::Hud => [name, c"KFGFxHudWrapper_Versus"]
                        .iter()
                        .any(|name| unsafe { self.named(class, name) }),
                    Replacement::FrontEnd => [
                        name,
                        c"KFGFxMoviePlayer_Manager_Versus",
                        c"KFGFxMoviePlayer_Manager_Tutorial",
                    ]
                    .iter()
                    .any(|name| unsafe { self.named(class, name) }),
                    Replacement::SecondaryHud => false,
                };
                if is_replacement {
                    return Some(class);
                }
            }
            class = unsafe { field(class, SUPER) };
        }
        unsafe { self.find_stock_class(name, package) }
    }
}

#[derive(Clone, Copy)]
enum Replacement {
    Hud,
    SecondaryHud,
    FrontEnd,
}

unsafe extern "system" fn process_event(
    object: Object,
    function: Object,
    params: *mut c_void,
    result: *mut c_void,
) {
    let hooks = HOOKS.get().expect("UI hooks initialized before use");
    let original = hooks.process_event;
    let named = |name| unsafe { hooks.named(function, name) };

    if let Some(widget) = unsafe { hooks.widget_to_hide(object, function, params) } {
        unsafe {
            original(object, function, params, result);
            hooks.hide_widget(widget);
        }
        return;
    }

    if TABS_COMPACTED.load(Ordering::Relaxed)
        && named(c"Callback_MenuBarTabChanged")
        && !params.is_null()
        && unsafe { field::<u16>(function, PARAM_SIZE) } == 4
        && unsafe { hooks.owned_by(function, c"KFGFxObject_Menu", c"KFGame") }
        && unsafe { hooks.main_menu() }
    {
        let mut menu = menu_at_tab(unsafe { field(params.cast(), 0) });
        unsafe { original(object, function, ptr::from_mut(&mut menu).cast(), result) };
        return;
    }

    let replacement = if named(c"ClientSetHUD") {
        Some((Replacement::Hud, c"ClientSetHUD", 8))
    } else if named(c"ClientSetFrontEnd") {
        Some((Replacement::FrontEnd, c"ClientSetFrontEnd", 12))
    } else if named(c"ClientSetSecondaryHUD") {
        Some((Replacement::SecondaryHud, c"ClientSetSecondaryHUD", 8))
    } else {
        None
    };

    if let Some((ui, name, size)) = replacement
        && !params.is_null()
        && unsafe { field::<u16>(function, 0xe2) } == size
        && unsafe { hooks.remote_client() }
        && let Some(stock_function) = unsafe { hooks.stock_function(field(object, CLASS), name) }
    {
        let class: Object = unsafe { field(params.cast(), 0) };
        let replacement = if class.is_null() || unsafe { hooks.stock_class(class) } {
            Some(class)
        } else {
            unsafe { hooks.stock_replacement(class, ui) }
        };
        if let Some(class) = replacement {
            let mut args = [class as usize, 0];
            if size == 12 {
                args[1] = unsafe { field::<u32>(params.cast(), 8) } as usize;
            }
            unsafe { original(object, stock_function, args.as_mut_ptr().cast(), result) };
        }
        return;
    }

    // Community HUD interactions (scoreboards, counters, and Canvas menus)
    // can draw independently of the game's primary HUD.
    if named(c"PostRender") && unsafe { hooks.remote_client() } {
        let owner: Object = unsafe { field(function, OUTER) };
        if !owner.is_null() && !unsafe { hooks.stock_class(owner) } {
            if let Some(stock_function) =
                unsafe { hooks.stock_function(field(object, CLASS), c"PostRender") }
                && unsafe { field::<u16>(stock_function, 0xe2) == field::<u16>(function, 0xe2) }
            {
                unsafe { original(object, stock_function, params, result) };
            }
            return;
        }
    }
    unsafe { original(object, function, params, result) };
}

unsafe extern "system" fn start_movie(player: Object, paused: i32) -> i32 {
    let hooks = HOOKS.get().expect("UI hooks initialized before use");
    if unsafe { hooks.remote_client() } {
        let movie: Object = unsafe { field(player, 0x10c) };
        if !movie.is_null() {
            let mut package = movie;
            for _ in 0..32 {
                let outer: Object = unsafe { field(package, OUTER) };
                if outer.is_null() {
                    break;
                }
                package = outer;
            }
            if !unsafe { hooks.stock_class(field(player, CLASS)) }
                || ![
                    c"UI_Controller",
                    c"UI_Controller_Orbis",
                    c"UI_HUD",
                    c"UI_Managers",
                    c"UI_Menus",
                    c"UI_PopUps",
                    c"UI_ScreenSize",
                    c"UI_Shared",
                    c"UI_Tutorial",
                    c"UI_Widgets",
                    c"UI_World",
                    c"UI_World_NaughtyList",
                    c"PartyMemberHUD_UI",
                ]
                .iter()
                .any(|name| unsafe { hooks.named(package, name) })
            {
                return 0;
            }
        }
    }
    unsafe { (hooks.start_movie)(player, paused) }
}

struct UiSites {
    objects: usize,
    world: usize,
    process_event: usize,
    start_movie: usize,
    assign: usize,
}

fn ui_sites(text: &[u8], rva: usize) -> io::Result<UiSites> {
    let objects = unique(
        text,
        "48 8B 05 ?? ?? ?? ?? 48 8B 0C D0 8B 41 10 48 0F BA E0 09 73 ?? 48 8D 4D 87",
        "UE3 object table reference",
    )?;
    let world = unique(
        text,
        "40 53 48 83 EC 20 48 8B 1D ?? ?? ?? ?? 48 85 DB 74 ?? 48 8B 9B 80 00 00 00 83 7B 68 FF",
        "UE3 current world reference",
    )?;
    Ok(UiSites {
        objects: relative_target(text, rva, objects + 3)?,
        world: relative_target(text, rva, world + 9)?,
        process_event: rva
            + unique(
                text,
                "40 55 41 56 41 57 48 81 EC B0 00 00 00 48 8D 6C 24 20 48 C7 45 78 FE FF FF FF",
                "UObject::ProcessEvent",
            )?,
        start_movie: rva
            + unique(
                text,
                "40 55 56 57 41 54 41 55 41 56 41 57 48 8D AC 24 E0 FE FF FF 48 81 EC 20 02 00 00",
                "UGFxMoviePlayer::Start",
            )?,
        assign: rva
            + unique(
                text,
                "48 89 5C 24 08 48 89 6C 24 18 48 89 74 24 20 57 48 83 EC 20 48 C7 05 ?? ?? ?? ?? 00 00 00 00 48 8B 42 24 48 8D 2D",
                "UE3 assignment opcode",
            )?,
    })
}

pub(super) unsafe fn install(
    image: Object,
    pe: &Image,
    text: &[u8],
    rva: usize,
    names: usize,
    native: *mut *mut c_void,
) -> io::Result<()> {
    let sites = ui_sites(text, rva)?;
    for address in [sites.objects, sites.world] {
        if !address.is_multiple_of(8)
            || pe
                .section_for(address, 16)
                .is_none_or(|section| section.flags & 0x8000_0000 == 0)
        {
            return Err(io::Error::other("Invalid KF2 UI table address"));
        }
    }
    let assign_slot = unsafe { AtomicPtr::from_ptr(native.add(EX_LET)) };
    let assign_original = unsafe { image.add(sites.assign).cast() };
    if assign_slot.load(Ordering::Acquire) != assign_original {
        return Err(io::Error::other("Unexpected UE3 assignment handler"));
    }

    let event_target = unsafe { image.add(sites.process_event).cast() };
    let movie_target = unsafe { image.add(sites.start_movie).cast() };
    let hook_error = |status| io::Error::other(format!("Cannot install KF2 UI hooks: {status:?}"));
    let event_original =
        unsafe { MinHook::create_hook(event_target, process_event as *mut c_void) }
            .map_err(hook_error)?;
    let movie_original = unsafe { MinHook::create_hook(movie_target, start_movie as *mut c_void) }
        .map_err(hook_error)?;
    HOOKS
        .set(Hooks {
            names: unsafe { image.add(names) } as usize,
            objects: unsafe { image.add(sites.objects) } as usize,
            world: unsafe { image.add(sites.world) } as usize,
            assign: unsafe { mem::transmute::<*mut c_void, NativeOpcode>(assign_original) },
            process_event: unsafe { mem::transmute::<*mut c_void, ProcessEvent>(event_original) },
            start_movie: unsafe { mem::transmute::<*mut c_void, StartMovie>(movie_original) },
        })
        .map_err(|_| io::Error::other("KF2 UI hooks already initialized"))?;

    assign_slot
        .compare_exchange(
            assign_original,
            assign as *mut c_void,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .map_err(|_| io::Error::other("UE3 assignment handler changed"))?;
    unsafe { MinHook::queue_enable_hook(event_target) }.map_err(hook_error)?;
    unsafe { MinHook::queue_enable_hook(movie_target) }.map_err(hook_error)?;
    unsafe { MinHook::apply_queued() }.map_err(hook_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_only_after_reading_the_verified_news_clip() {
        let mut script = [0; NEWS_SCRIPT_LEN];
        script[0] = 0x0f;
        script[0x13..0x25].copy_from_slice(b"\x1fwhatsNewButton\0\x4a\x16");
        script[NEWS_SCRIPT_LEN - 3..].copy_from_slice(&[0x04, 0x0b, 0x53]);
        assert_eq!(news_return(&script, 1), Some(NEWS_SCRIPT_LEN - 3));
        assert_eq!(news_return(&script, 0x26), None);
        assert_eq!(news_return(&script[..NEWS_SCRIPT_LEN - 1], 1), None);
        script[0x14] = b'x';
        assert_eq!(news_return(&script, 1), None);
    }

    #[test]
    fn compacted_tabs_keep_the_original_menu_ids() {
        let visible = [0, 1, 2, OPTIONS_TAB, EXIT_TAB];
        assert_eq!(
            (0..VISIBLE_TAB_COUNT).map(menu_at_tab).collect::<Vec<_>>(),
            visible
        );
        assert_eq!(visible.map(selected_tab), [0, 1, 2, 3, 4]);
        assert!((VAULT_TAB..OPTIONS_TAB).all(|menu| selected_tab(menu) == 0));
    }
}
