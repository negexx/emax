//! App-state and app-constrained change notifications for the title.
//!
//! A console title is suspended when the user leaves it and constrained when the system reclaims its memory, and the
//! title registers routines that react to those transitions. A desktop host is never suspended or constrained: the
//! title runs in an ordinary desktop process that Windows neither quiesces nor shrinks. The registrations are
//! therefore no-ops that hand back a token and never call the routine, and unregister accepts every token so the
//! title's shutdown code proceeds unchanged.
//!
//! The entry points do exist as desktop exports: on 2026-12-04, both the `api-ms-win-core-psm-appnotify-l1-1-0` and
//! `api-ms-win-core-psm-appnotify-l1-1-1` contracts resolved all four to `twinapi.appcore.dll`. This module still
//! answers them instead of forwarding: a desktop Win32 host never receives the PLM suspend or constrain transition, so
//! the system implementation would register for transitions that never arrive.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `ERROR_SUCCESS` (`winerror.h`): the call succeeded.
const ERROR_SUCCESS: u32 = 0;
/// `ERROR_INVALID_PARAMETER` (`winerror.h`): one argument is not valid for the call.
const ERROR_INVALID_PARAMETER: u32 = 87;

/// The next registration token. Tokens start at 1, so every issued token is non-null, and the counter never repeats a
/// value for the process's lifetime.
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);

/// A fresh token, skipping zero in the impossible case the counter wraps all the way around.
fn issue_token() -> usize {
    loop {
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        if token != 0 {
            return token;
        }
    }
}

/// The shared register body: hands `registration` a fresh token, or refuses a null out-pointer without writing.
///
/// # Safety
/// `registration` is null or writable for one pointer.
unsafe fn register(registration: *mut *mut c_void) -> u32 {
    if registration.is_null() {
        tracing::debug!("app-state registration refused: invalid parameter");
        return ERROR_INVALID_PARAMETER;
    }
    let token = issue_token();
    // SAFETY: the caller guarantees `registration` is non-null and writable for one pointer.
    unsafe { registration.write(token as *mut c_void) };
    ERROR_SUCCESS
}

/// Registers an app-state routine and returns `ERROR_SUCCESS` with a token through `registration`.
///
/// The desktop never suspends or constrains the host, so the routine is never called.
///
/// # Safety
/// As `RegisterAppStateChangeNotification`: `registration` is a null or writable out-pointer, and `routine` is the
/// routine's address, which this HLE never calls.
pub unsafe extern "system" fn RegisterAppStateChangeNotification(
    _routine: *const c_void,
    _context: *mut c_void,
    registration: *mut *mut c_void,
) -> u32 {
    // SAFETY: the caller upholds the out-pointer's contract, which `register` repeats.
    unsafe { register(registration) }
}

/// Accepts any app-state registration token and does nothing.
///
/// # Safety
/// As `UnregisterAppStateChangeNotification`: `registration` is an issued token or any other value; it is never
/// dereferenced.
pub unsafe extern "system" fn UnregisterAppStateChangeNotification(_registration: *mut c_void) {}

/// Registers an app-constrained routine and returns `ERROR_SUCCESS` with a token through `registration`.
///
/// The desktop never suspends or constrains the host, so the routine is never called.
///
/// # Safety
/// As `RegisterAppConstrainedChangeNotification`: `registration` is a null or writable out-pointer, and `routine` is
/// the routine's address, which this HLE never calls.
pub unsafe extern "system" fn RegisterAppConstrainedChangeNotification(
    _routine: *const c_void,
    _context: *mut c_void,
    registration: *mut *mut c_void,
) -> u32 {
    // SAFETY: the caller upholds the out-pointer's contract, which `register` repeats.
    unsafe { register(registration) }
}

/// Accepts any app-constrained registration token and does nothing.
///
/// # Safety
/// As `UnregisterAppConstrainedChangeNotification`: `registration` is an issued token or any other value; it is never
/// dereferenced.
pub unsafe extern "system" fn UnregisterAppConstrainedChangeNotification(
    _registration: *mut c_void,
) {
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::ptr;

    use super::{
        ERROR_INVALID_PARAMETER, ERROR_SUCCESS, RegisterAppConstrainedChangeNotification,
        RegisterAppStateChangeNotification, UnregisterAppConstrainedChangeNotification,
        UnregisterAppStateChangeNotification,
    };

    /// The routine a title would register. A desktop host never signals a state change, so a call to it is a bug the
    /// tests surface as a panic.
    extern "system" fn panicking_routine(_quiesced: u8, _context: *mut c_void) {
        panic!("an app-state routine is never called on the desktop");
    }

    fn routine() -> *const c_void {
        (panicking_routine as *const ()).cast::<c_void>()
    }

    #[test]
    fn registrations_return_success_with_distinct_non_null_tokens() {
        let mut first = ptr::null_mut();
        let mut second = ptr::null_mut();
        // SAFETY: both out-pointers are writable for one pointer.
        let first_status =
            unsafe { RegisterAppStateChangeNotification(routine(), ptr::null_mut(), &mut first) };
        // SAFETY: as above.
        let second_status =
            unsafe { RegisterAppStateChangeNotification(routine(), ptr::null_mut(), &mut second) };
        assert_eq!(
            (first_status, second_status),
            (ERROR_SUCCESS, ERROR_SUCCESS)
        );
        assert!(!first.is_null(), "the first token is non-null");
        assert!(!second.is_null(), "the second token is non-null");
        assert_ne!(first, second, "two registrations get distinct tokens");

        let mut constrained = ptr::null_mut();
        // SAFETY: the out-pointer is writable for one pointer.
        let status = unsafe {
            RegisterAppConstrainedChangeNotification(routine(), ptr::null_mut(), &mut constrained)
        };
        assert_eq!(status, ERROR_SUCCESS);
        assert!(!constrained.is_null(), "the constrained token is non-null");
        assert_ne!(constrained, first);
        assert_ne!(constrained, second);
    }

    #[test]
    fn a_registered_routine_is_never_called() {
        // The routine panics, so a successful registration that leaves the token intact also proves the HLE never
        // invoked it.
        let mut registration = ptr::null_mut();
        // SAFETY: the out-pointer is writable for one pointer; the routine pointer is never called.
        let status = unsafe {
            RegisterAppStateChangeNotification(routine(), ptr::dangling_mut(), &mut registration)
        };
        assert_eq!(status, ERROR_SUCCESS);
        assert!(!registration.is_null());
    }

    #[test]
    fn a_null_registration_pointer_returns_invalid_parameter_and_writes_nothing() {
        let untouched = 0x5a5a_5a5au32;
        let mut context = untouched;
        let context = (&mut context as *mut u32).cast::<c_void>();

        // SAFETY: the out-pointer is null, which is the refused case; `context` points to a live local.
        let status =
            unsafe { RegisterAppStateChangeNotification(routine(), context, ptr::null_mut()) };
        assert_eq!(status, ERROR_INVALID_PARAMETER);
        // SAFETY: `context` points to `context`'s own live local, which the call must not touch.
        assert_eq!(unsafe { *context.cast::<u32>() }, untouched);

        // SAFETY: as above, for the constrained form.
        let status = unsafe {
            RegisterAppConstrainedChangeNotification(routine(), context, ptr::null_mut())
        };
        assert_eq!(status, ERROR_INVALID_PARAMETER);
        // SAFETY: as above.
        assert_eq!(unsafe { *context.cast::<u32>() }, untouched);
    }

    #[test]
    fn unregister_accepts_issued_unknown_and_null_tokens_without_effect() {
        let mut issued = ptr::null_mut();
        // SAFETY: the out-pointer is writable for one pointer.
        let status =
            unsafe { RegisterAppStateChangeNotification(routine(), ptr::null_mut(), &mut issued) };
        assert_eq!(status, ERROR_SUCCESS);

        // SAFETY: `issued` is a token this process issued; the call never dereferences it.
        unsafe { UnregisterAppStateChangeNotification(issued) };
        // SAFETY: unregistering the same token twice is a no-op, as is an unknown token and a null one.
        unsafe { UnregisterAppStateChangeNotification(issued) };
        // SAFETY: an unknown token is accepted; the HLE never dereferences it.
        unsafe { UnregisterAppStateChangeNotification(ptr::dangling_mut()) };
        // SAFETY: a null token is the documented no-op.
        unsafe { UnregisterAppStateChangeNotification(ptr::null_mut()) };

        let mut after = ptr::null_mut();
        // SAFETY: the out-pointer is writable for one pointer.
        let status =
            unsafe { RegisterAppStateChangeNotification(routine(), ptr::null_mut(), &mut after) };
        assert_eq!(status, ERROR_SUCCESS);
        assert!(!after.is_null(), "later registrations still succeed");
        assert_ne!(after, issued, "a later token is still fresh");

        let mut constrained = ptr::null_mut();
        // SAFETY: the out-pointer is writable for one pointer.
        let status = unsafe {
            RegisterAppConstrainedChangeNotification(routine(), ptr::null_mut(), &mut constrained)
        };
        assert_eq!(status, ERROR_SUCCESS);
        // SAFETY: `constrained` is a token this process issued; the call never dereferences it.
        unsafe { UnregisterAppConstrainedChangeNotification(constrained) };
        // SAFETY: an unknown token and a null token are accepted too.
        unsafe { UnregisterAppConstrainedChangeNotification(ptr::dangling_mut()) };
        // SAFETY: as above.
        unsafe { UnregisterAppConstrainedChangeNotification(ptr::null_mut()) };
    }
}
