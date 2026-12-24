use std::cell::Cell;
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SortKey {
    Name,
    Type,
    Distance,
    Seen,
}

impl SortKey {
    pub fn title(self) -> &'static str {
        match self {
            SortKey::Name => "Name",
            SortKey::Type => "Type",
            SortKey::Distance => "Distance",
            SortKey::Seen => "Seen",
        }
    }
}

pub struct Entry {
    pub name: String,
    pub kind: String,
    pub distance: f32,
    pub seen: f64,
}

impl Entry {
    fn compare(&self, other: &Self, key: SortKey) -> Ordering {
        match key {
            SortKey::Name => self.name.to_lowercase().cmp(&other.name.to_lowercase()),
            SortKey::Type => self.kind.to_lowercase().cmp(&other.kind.to_lowercase()),
            SortKey::Distance => self.distance.total_cmp(&other.distance),
            SortKey::Seen => self.seen.round().total_cmp(&other.seen.round()),
        }
    }
}

pub struct View {
    pub key: SortKey,
    pub descending: bool,
    pub filter: Option<String>,
    pub selected: Option<String>,
    offset: Cell<usize>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            key: SortKey::Distance,
            descending: false,
            filter: None,
            selected: None,
            offset: Cell::new(0),
        }
    }
}

impl View {
    pub fn sort_by(&mut self, key: SortKey) {
        self.descending = self.key == key && !self.descending;
        self.key = key;
        self.selected = None;
        self.offset.set(0);
    }

    pub fn next_filter(&mut self, mut kinds: Vec<String>) {
        kinds.sort();
        kinds.dedup();
        self.filter = match &self.filter {
            None => kinds.into_iter().next(),
            Some(current) => kinds.into_iter().find(|kind| kind > current),
        };
        self.selected = None;
        self.offset.set(0);
    }

    pub fn select(&mut self, delta: isize, ids: &[String]) {
        let next = match self.position(ids) {
            Some(index) => index.saturating_add_signed(delta).min(ids.len() - 1),
            None => self.offset.get(),
        };
        self.selected = ids.get(next).cloned();
    }

    pub fn position(&self, ids: &[String]) -> Option<usize> {
        ids.iter().position(|id| Some(id) == self.selected.as_ref())
    }

    pub fn first_visible(&self, selected: Option<usize>, count: usize, visible: usize) -> usize {
        let mut offset = self.offset.get().min(count.saturating_sub(visible));
        if let Some(index) = selected {
            offset = offset.clamp((index + 1).saturating_sub(visible.max(1)), index);
        }
        self.offset.set(offset);
        offset
    }

    pub fn arrange<T>(&self, items: Vec<T>, describe: impl Fn(&T) -> Entry) -> Vec<T> {
        let mut entries: Vec<(Entry, T)> = items
            .into_iter()
            .map(|item| (describe(&item), item))
            .filter(|(entry, _)| self.filter.as_ref().is_none_or(|kind| *kind == entry.kind))
            .collect();
        entries.sort_by(|(a, _), (b, _)| {
            let order = a.compare(b, self.key);
            let order = if self.descending {
                order.reverse()
            } else {
                order
            };
            order.then_with(|| a.compare(b, SortKey::Name))
        });
        entries.into_iter().map(|(_, item)| item).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Row = (&'static str, &'static str, f32, f64);
    const ROWS: [Row; 4] = [
        ("beta", "router", 3.0, 9.0),
        ("Alpha", "device", 7.0, 1.0),
        ("gamma", "router", 1.0, 5.0),
        ("delta", "device", 5.0, 5.2),
    ];

    fn names(view: &View) -> Vec<&'static str> {
        let describe = |row: &Row| Entry {
            name: row.0.into(),
            kind: row.1.into(),
            distance: row.2,
            seen: row.3,
        };
        view.arrange(ROWS.to_vec(), describe)
            .into_iter()
            .map(|row| row.0)
            .collect()
    }

    #[test]
    fn sorts_every_column_in_both_directions() {
        let mut view = View::default();
        assert_eq!(names(&view), ["gamma", "beta", "delta", "Alpha"]);
        let expected = [
            (
                SortKey::Name,
                ["Alpha", "beta", "delta", "gamma"],
                ["gamma", "delta", "beta", "Alpha"],
            ),
            (
                SortKey::Type,
                ["Alpha", "delta", "beta", "gamma"],
                ["beta", "gamma", "Alpha", "delta"],
            ),
            (
                SortKey::Seen,
                ["Alpha", "delta", "gamma", "beta"],
                ["beta", "delta", "gamma", "Alpha"],
            ),
            (
                SortKey::Distance,
                ["gamma", "beta", "delta", "Alpha"],
                ["Alpha", "delta", "beta", "gamma"],
            ),
        ];
        for (key, ascending, descending) in expected {
            view.sort_by(key);
            assert_eq!(names(&view), ascending, "{key:?} ascending");
            view.sort_by(key);
            assert_eq!(names(&view), descending, "{key:?} descending");
        }
    }

    #[test]
    fn filter_cycles_through_types_and_back_to_all() {
        let mut view = View::default();
        let kinds = || ROWS.iter().map(|row| row.1.to_string()).collect();
        let mut seen = Vec::new();
        for _ in 0..3 {
            view.next_filter(kinds());
            seen.push(names(&view).len());
        }
        assert_eq!((seen, view.filter), (vec![2, 2, 4], None));
    }

    #[test]
    fn selection_follows_a_device_and_stays_visible() {
        let ids = |text: &str| text.chars().map(String::from).collect::<Vec<_>>();
        let mut view = View::default();
        view.select(1, &ids("abcd"));
        assert_eq!(view.selected.as_deref(), Some("a"));
        view.select(10, &ids("abcd"));
        assert_eq!(view.selected.as_deref(), Some("d"));
        assert_eq!(view.first_visible(view.position(&ids("abcd")), 4, 2), 2);
        assert_eq!(view.first_visible(view.position(&ids("dabc")), 4, 2), 0);
        view.select(1, &[]);
        assert_eq!(view.selected, None);
    }
}
