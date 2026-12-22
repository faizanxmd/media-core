//! Decoded pictures waiting for the player's verdict: the player knows a picture by an index
//! (MediaCodec's output buffer index) and later shows or drops it by that index.

pub struct Slots<T> {
    items: Vec<Option<T>>,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Slots { items: Vec::new() }
    }
}

impl<T> Slots<T> {
    /// Saving `v`, returning its index (the lowest free one).
    pub fn put(&mut self, v: T) -> usize {
        match self.items.iter().position(Option::is_none) {
            Some(i) => {
                self.items[i] = Some(v);
                i
            }
            None => {
                self.items.push(Some(v));
                self.items.len() - 1
            }
        }
    }

    /// Gives back what `index` holds, once.
    pub fn take(&mut self, index: usize) -> Option<T> {
        self.items.get_mut(index).and_then(Option::take)
    }

    pub fn len(&self) -> usize {
        self.items.iter().filter(|x| x.is_some()).count()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indices_are_reused_and_taken_once() {
        let mut s = Slots::default();
        assert_eq!((s.put("a"), s.put("b"), s.put("c")), (0, 1, 2));
        assert_eq!(s.take(1), Some("b"));
        assert_eq!(s.take(1), None);
        assert_eq!(s.take(99), None);
        assert_eq!(s.put("d"), 1);
        assert_eq!(s.len(), 3);
        s.clear();
        assert_eq!(s.len(), 0);
        assert_eq!(s.take(0), None);
    }
}
