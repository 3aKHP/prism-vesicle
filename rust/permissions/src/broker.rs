use std::{
    collections::VecDeque,
    sync::{Mutex, mpsc},
};

use crate::{PermissionRequest, PermissionResolution, timestamp};

struct Pending {
    request: PermissionRequest,
    reply: mpsc::Sender<PermissionResolution>,
}

/// Parent-owned FIFO. A child waits on the receiver returned by enqueue.
#[derive(Default)]
pub struct ToolPermissionBroker {
    queue: Mutex<VecDeque<Pending>>,
}

impl ToolPermissionBroker {
    pub fn enqueue(&self, request: PermissionRequest) -> mpsc::Receiver<PermissionResolution> {
        let (reply, receiver) = mpsc::channel();
        self.queue
            .lock()
            .expect("permission queue")
            .push_back(Pending { request, reply });
        receiver
    }

    pub fn active(&self) -> Option<PermissionRequest> {
        self.queue
            .lock()
            .expect("permission queue")
            .front()
            .map(|entry| entry.request.clone())
    }

    pub fn resolve(&self, request_id: &str, resolution: PermissionResolution) -> bool {
        let mut queue = self.queue.lock().expect("permission queue");
        if queue
            .front()
            .is_none_or(|entry| entry.request.id != request_id)
        {
            return false;
        }
        let entry = queue.pop_front().expect("active request");
        let _ = entry.reply.send(resolution);
        true
    }

    pub fn cancel(&self, request_id: &str) -> bool {
        let mut queue = self.queue.lock().expect("permission queue");
        let Some(index) = queue
            .iter()
            .position(|entry| entry.request.id == request_id)
        else {
            return false;
        };
        let entry = queue.remove(index).expect("queued request");
        let _ = entry.reply.send(PermissionResolution::Reject {
            feedback: Some(
                "The requesting SubAgent was cancelled before permission was resolved.".into(),
            ),
            resolved_at: timestamp(),
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PermissionRuntimeOptions, create_permission_request};

    #[test]
    fn a_parent_can_resolve_only_the_queue_head_after_a_child_cancels() {
        let broker = ToolPermissionBroker::default();
        let request = |id| {
            create_permission_request(
                "parent",
                id,
                "write_file",
                r#"{"path":"workspace/draft.txt","content":"draft"}"#,
                &PermissionRuntimeOptions::default(),
                None,
            )
            .unwrap()
        };
        let first = request("first");
        let second = request("second");
        let third = request("third");
        let first_reply = broker.enqueue(first.clone());
        let second_reply = broker.enqueue(second.clone());
        let third_reply = broker.enqueue(third.clone());
        let allow = PermissionResolution::AllowOnce {
            resolved_at: timestamp(),
        };

        assert!(!broker.resolve(&third.id, allow.clone()));
        std::thread::scope(|scope| {
            assert!(scope.spawn(|| broker.cancel(&second.id)).join().unwrap());
        });
        assert!(matches!(
            second_reply.recv().unwrap(),
            PermissionResolution::Reject { .. }
        ));
        assert_eq!(broker.active().unwrap().id, first.id);
        assert!(broker.resolve(&first.id, allow.clone()));
        assert_eq!(first_reply.recv().unwrap(), allow);
        assert_eq!(broker.active().unwrap().id, third.id);
        assert!(broker.resolve(&third.id, allow));
        assert!(matches!(
            third_reply.recv().unwrap(),
            PermissionResolution::AllowOnce { .. }
        ));
        assert!(broker.active().is_none());
    }
}
