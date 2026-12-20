#[derive(Debug, PartialEq, Eq)]
pub enum ProtectedEntryReason {
    SecureInput,
    Untrusted,
    SecureField,
    UnknownFocus,
}

pub fn ax_attribute<T>(status: i32, value: Option<T>) -> Result<Option<T>, ProtectedEntryReason> {
    const ATTRIBUTE_UNSUPPORTED: i32 = -25205;
    const NO_VALUE: i32 = -25212;
    match status {
        0 if value.is_some() => Ok(value),
        ATTRIBUTE_UNSUPPORTED | NO_VALUE => Ok(None),
        _ => Err(ProtectedEntryReason::UnknownFocus),
    }
}

pub fn evaluate_protected_entry(
    secure_input_enabled: bool,
    ax_trusted: bool,
    focused_role: Option<&str>,
    focused_subrole: Result<Option<&str>, ProtectedEntryReason>,
) -> Result<(), ProtectedEntryReason> {
    use ProtectedEntryReason::*;
    if secure_input_enabled {
        return Err(SecureInput);
    }
    if !ax_trusted {
        return Err(Untrusted);
    }
    if focused_role == Some("AXSecureTextField") || focused_subrole == Ok(Some("AXSecureTextField"))
    {
        return Err(SecureField);
    }
    if focused_role.is_none_or(str::is_empty) || focused_subrole? == Some("") {
        return Err(UnknownFocus);
    }
    Ok(())
}

pub fn is_protected_key_down(key: &str, cmd_held: bool) -> bool {
    if cmd_held {
        return key.eq_ignore_ascii_case("v");
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => ch != '\0' && !ch.is_control(),
        _ => key.eq_ignore_ascii_case("space"),
    }
}

/// Recording only blacks out on positive evidence. In particular the desktop
/// and applications without a focused AX element are normal recording targets.
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
pub fn is_protected_input_active() -> bool {
    use std::ffi::{CStr, c_char, c_void};

    type CFRef = *const c_void;
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateSystemWide() -> CFRef;
        fn AXUIElementGetTypeID() -> usize;
        fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
        fn AXUIElementCopyAttributeValue(element: CFRef, key: CFRef, value: *mut CFRef) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CFRef);
        fn CFGetTypeID(value: CFRef) -> usize;
        fn CFEqual(a: CFRef, b: CFRef) -> u8;
        fn CFStringCreateWithCString(
            allocator: CFRef,
            bytes: *const c_char,
            encoding: u32,
        ) -> CFRef;
    }

    // This module also builds standalone in the native macOS integration suite.
    struct OwnedCF(CFRef);
    impl Drop for OwnedCF {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) }
        }
    }

    impl OwnedCF {
        fn string(name: &CStr) -> Option<Self> {
            let value =
                unsafe { CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), 0x08000100) };
            (!value.is_null()).then(|| Self(value))
        }

        fn attribute(&self, name: &CStr) -> Option<Self> {
            let key = Self::string(name)?;
            let mut value = std::ptr::null();
            let status = unsafe { AXUIElementCopyAttributeValue(self.0, key.0, &mut value) };
            ax_attribute(status, (!value.is_null()).then(|| Self(value)))
                .ok()
                .flatten()
        }
    }

    unsafe {
        if IsSecureEventInputEnabled() != 0 {
            return true;
        }
        if AXIsProcessTrusted() == 0 {
            return false;
        }
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return false;
        }
        let system = OwnedCF(system);
        AXUIElementSetMessagingTimeout(system.0, 0.15);
        let Some(focused) = system
            .attribute(c"AXFocusedUIElement")
            .filter(|el| CFGetTypeID(el.0) == AXUIElementGetTypeID())
        else {
            return false;
        };
        AXUIElementSetMessagingTimeout(focused.0, 0.15);
        let Some(secure) = OwnedCF::string(c"AXSecureTextField") else {
            return false;
        };
        [c"AXRole", c"AXSubrole"].into_iter().any(|key| {
            focused
                .attribute(key)
                .is_some_and(|value| CFEqual(value.0, secure.0) != 0)
        })
    }
}
