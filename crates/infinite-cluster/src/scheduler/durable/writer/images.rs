//! Committed and speculative images share a bound on retained capacity.
//! Only committed images can be reused. Failed batches drop their candidates.
use super::*;
use std::collections::VecDeque;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 64;

#[derive(Default)]
pub(super) struct Images {
    entries: VecDeque<MapImage>,
    bytes: usize,
}

impl Images {
    pub fn take(&mut self, stamp: ImageStamp) -> Option<MapImage> {
        let index = self
            .entries
            .iter()
            .position(|i| i.stamp.authority.key == stamp.authority.key)?;
        let image = self.entries.remove(index)?;
        self.bytes -= image.bytes.capacity();
        (image.stamp == stamp).then_some(image)
    }

    pub fn insert(&mut self, image: MapImage) {
        let size = image.bytes.capacity();
        if size > MAX_BYTES {
            return;
        }
        self.reserve(1, size);
        self.bytes += size;
        self.entries.push_back(image);
    }

    pub fn allow_for(&mut self, staged: &Images) {
        self.reserve(staged.entries.len(), staged.bytes);
    }

    fn reserve(&mut self, count: usize, bytes: usize) {
        while self.entries.len() + count > MAX_ENTRIES || self.bytes + bytes > MAX_BYTES {
            self.bytes -= self.entries.pop_front().unwrap().bytes.capacity();
        }
    }

    pub fn publish(self, ready: &mut Images, committed: &[(Ack, ImageStamp)]) {
        for image in self.entries {
            if committed.iter().any(|(_, stamp)| *stamp == image.stamp) {
                ready.insert(image);
            }
        }
    }
}
