use std::io;

pub const IOPRIO_CLASS_SHIFT: i32 = 13;
pub const IOPRIO_PRIO_MASK: i32 = (1 << IOPRIO_CLASS_SHIFT) - 1;

pub const IOPRIO_CLASS_NONE: i32 = 0;
pub const IOPRIO_CLASS_RT: i32 = 1;
pub const IOPRIO_CLASS_BE: i32 = 2;
pub const IOPRIO_CLASS_IDLE: i32 = 3;

pub const IOPRIO_WHO_PROCESS: i32 = 1;

#[inline]
pub const fn ioprio_prio_value(class: i32, data: i32) -> i32 {
    // Unmasked data bleeds into the class bits: a malformed rule asking for
    // ionice 8192 would silently select a different I/O class.
    (class << IOPRIO_CLASS_SHIFT) | (data & IOPRIO_PRIO_MASK)
}

/// Whether a class is one a task can actually hold.
///
/// `IOPRIO_CLASS_NONE` is the "nothing was set" reading, not a priority, which
/// is also why it must never be written back: the kernel's default for a new
/// task is best-effort, not `none`.
#[inline]
pub const fn ioprio_valid(class: i32) -> bool {
    class != IOPRIO_CLASS_NONE
}

/// # Safety
///
/// Makes a raw `ioprio_set` syscall. The caller must ensure `which` and `who`
/// are valid, and `ioprio` is correctly formatted using `ioprio_prio_value`.
pub fn ioprio_set(which: i32, who: i32, ioprio: i32) -> io::Result<()> {
    // SAFETY: all three are scalar syscall arguments. A bad target or an
    // invalid priority fails with an errno; no memory is passed to the kernel.
    let ret = unsafe { libc::syscall(libc::SYS_ioprio_set, which, who, ioprio) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// # Safety
///
/// Makes a raw `ioprio_get` syscall. The caller must ensure `which` and `who`
/// refer to valid targets.
pub fn ioprio_get(which: i32, who: i32) -> io::Result<i32> {
    // SAFETY: both are scalar syscall arguments; an invalid target fails with
    // an errno and no memory is passed to the kernel.
    let ret = unsafe { libc::syscall(libc::SYS_ioprio_get, which, who) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_priority_data_cannot_bleed_into_the_class_bits() {
        assert_eq!(ioprio_prio_value(IOPRIO_CLASS_IDLE, 3), (3 << 13) | 3);
        assert_eq!(
            ioprio_prio_value(IOPRIO_CLASS_IDLE, i32::MAX),
            (IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT) | IOPRIO_PRIO_MASK
        );
    }
}
