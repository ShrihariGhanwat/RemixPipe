use super::lifetime;
use lifetime::{Mailbox, Submission, Terminal};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use usbdac_player::{CloseOutcome, CloseReceipt, PlaybackError};

#[test]
fn full_event_queue_cannot_lose_the_terminal_record() {
    let mailbox = Mailbox::default();
    for _ in 0..256 {
        mailbox.event(vec![1]).unwrap();
    }
    assert_eq!(mailbox.event(vec![2]), Err(PlaybackError::QueueOverflow));
    let receipt = Terminal {
        sequence: 9,
        outcome: CloseOutcome::Unresolved,
        receipt: vec![1, 2],
    };
    assert_eq!(mailbox.terminal(receipt.clone()), Ok(true));
    assert_eq!(mailbox.terminal(receipt.clone()), Ok(false));
    assert_eq!(mailbox.read_terminal(), Some(receipt));
}

#[test]
fn caller_timeout_does_not_rewrite_a_later_terminal_or_release_callback_lease() {
    let mailbox = Mailbox::default();
    let callback = mailbox.callback_guard();
    let deadline = mailbox
        .start_close_deadline(Duration::from_secs(2))
        .unwrap();
    mailbox.expire_deadline(deadline);
    assert_eq!(
        mailbox.caller_receipt(),
        Some(CloseReceipt::CallerDeadlineUnresolved)
    );
    assert!(!mailbox.callbacks_quiescent());
    mailbox
        .terminal(Terminal {
            sequence: 1,
            outcome: CloseOutcome::Unresolved,
            receipt: vec![],
        })
        .unwrap();
    assert_eq!(
        mailbox.caller_receipt(),
        Some(CloseReceipt::CallerDeadlineUnresolved)
    );
    assert_eq!(
        mailbox.read_terminal().unwrap().outcome,
        CloseOutcome::Unresolved
    );
    drop(callback);
    assert!(mailbox.callbacks_quiescent());
}

#[test]
fn concurrent_commands_are_allocated_and_submitted_in_the_same_order() {
    let submit = Arc::new(Submission::default());
    let barrier = Arc::new(Barrier::new(9));
    let received = Arc::new(Mutex::new(Vec::new()));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (submit, barrier, received) = (submit.clone(), barrier.clone(), received.clone());
            std::thread::spawn(move || {
                barrier.wait();
                submit
                    .send(|id| {
                        received.lock().unwrap().push(id);
                        Ok(())
                    })
                    .unwrap();
            })
        })
        .collect();
    barrier.wait();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(*received.lock().unwrap(), (1..=8).collect::<Vec<_>>());
}
