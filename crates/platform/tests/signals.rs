// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Listening for signals.

#![cfg(all(unix, not(target_arch = "wasm32")))]

use platform::process::Signals;
use std::time::Duration;

/// Whether `signal` has its default action.
fn is_default(signal: i32) -> bool {
    // SAFETY: all-zero bytes are a valid `sigaction`, and a null action leaves the action as it is.
    unsafe {
        let mut action = std::mem::zeroed::<libc::sigaction>();
        assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut action), 0);
        action.sa_sigaction == libc::SIG_DFL
    }
}

#[test]
fn a_signal_is_delivered_until_its_registrations_are_released() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // The second round installs the handler again after the default action was restored.
    for _ in 0..2 {
        // Listening doesn't need an entered runtime.
        let mut signals = Signals::listen(libc::SIGUSR1).unwrap();
        let other = Signals::listen(libc::SIGUSR1).unwrap();
        runtime.block_on(async {
            // SAFETY: the signal has a handler.
            unsafe { libc::raise(libc::SIGUSR1) };
            tokio::time::timeout(Duration::from_secs(10), signals.next())
                .await
                .expect("the signal was delivered");
        });
        let registration = signals.registration().upgrade().unwrap();
        registration.release();
        registration.release();
        assert!(!is_default(libc::SIGUSR1));
        drop(other);
        assert!(is_default(libc::SIGUSR1));
    }
}

#[test]
fn signals_that_cannot_be_handled_are_refused() {
    let refusal = |signal| Signals::listen(signal).err().expect("listening fails");
    assert_eq!(refusal(libc::SIGKILL).raw_os_error(), Some(libc::EINVAL));
    assert_eq!(
        refusal(libc::SIGSEGV).kind(),
        std::io::ErrorKind::Unsupported
    );
}
