/// A simple splitter that uses `memchr` to find the next delimiter.
pub(crate) struct MemchrSplitter<'a> {
    memchr: memchr::Memchr<'a>,
    haystack: &'a str,
    offset: usize,
}

impl<'a> MemchrSplitter<'a> {
    #[inline]
    pub(crate) fn split(haystack: &'a str, delimiter: u8) -> Self {
        Self {
            memchr: memchr::Memchr::new(delimiter, haystack.as_bytes()),
            haystack,
            offset: 0,
        }
    }
}

impl<'a> Iterator for MemchrSplitter<'a> {
    type Item = &'a str;

    #[inline(always)]
    #[expect(clippy::inline_always)]
    fn next(&mut self) -> Option<Self::Item> {
        match self.memchr.next() {
            Some(index) => {
                let start = self.offset;
                self.offset = index + 1;
                Some(&self.haystack[start..index])
            }
            None if self.offset < self.haystack.len() => {
                let start = self.offset;
                self.offset = self.haystack.len();
                Some(&self.haystack[start..])
            }
            None => None,
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        // We know we'll return at least one item if there's remaining text.
        let min = usize::from(self.offset < self.haystack.len());

        // Each remaining byte can yield at most one item: a delimiter produces
        // a piece (possibly empty), and a final unterminated piece produces one
        // more. Consecutive delimiters mean the old `div_ceil(2)` bound could
        // underestimate the actual count (e.g. "----" yields four pieces).
        let remaining = self.haystack.len() - self.offset;
        let max = remaining;

        (min, Some(max))
    }
}

#[cfg(test)]
mod tests {
    use super::MemchrSplitter;

    #[test]
    fn size_hint_bounds_the_item_count() {
        for (input, delimiter) in [
            ("", b'-'),
            ("-", b'-'),
            ("--", b'-'),
            ("---", b'-'),
            ("----", b'-'),
            ("a-b", b'-'),
            ("a--b", b'-'),
            ("a....b", b'.'),
        ] {
            let iter = MemchrSplitter::split(input, delimiter);
            let (lower, upper) = iter.size_hint();
            let count = iter.count();

            assert!(
                lower <= count,
                "lower {lower} > count {count} for {input:?}"
            );
            assert!(
                upper.is_some_and(|upper| upper >= count),
                "upper {upper:?} < count {count} for {input:?}"
            );
        }
    }
}
