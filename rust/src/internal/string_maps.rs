// The StringMaps of a worker (req.query and req.params), and the strings in them. A request
// that is done gives its maps back, with their names and values (see give_back), and the next
// request's query string and route parameters are written into those, so a worker that has
// been running a while parses them without allocating anything. Like header_maps.rs, for the
// maps of the headers.

use std::cell::RefCell;

use crate::types::StringMap;

// How many maps and strings a worker keeps, and how big one can be to be kept
const KEPT_MAPS: usize = 64;
const MAX_MAP_CAPACITY: usize = 64;
const KEPT_STRINGS: usize = 256;
const MAX_STRING_CAPACITY: usize = 1024;

thread_local! {
    static MAPS: RefCell<Vec<StringMap>> = const { RefCell::new(Vec::new()) };
    static STRINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

// An empty map with room for `entries`
pub(crate) fn take(entries: usize) -> StringMap {
    let mut map = MAPS
        .try_with(|maps| maps.try_borrow_mut().ok()?.pop())
        .ok()
        .flatten()
        .unwrap_or_default();
    map.reserve(entries);
    map
}

// An empty string
pub(crate) fn take_string() -> String {
    STRINGS
        .try_with(|strings| strings.try_borrow_mut().ok()?.pop())
        .ok()
        .flatten()
        .unwrap_or_default()
}

// A string that isn't needed anymore
pub(crate) fn give_back_string(mut string: String) {
    let capacity = string.capacity();
    if capacity == 0 || capacity > MAX_STRING_CAPACITY {
        return;
    }
    string.clear();
    let _ = STRINGS.try_with(|strings| {
        if let Ok(mut strings) = strings.try_borrow_mut() {
            if strings.len() < KEPT_STRINGS {
                strings.push(string);
            }
        }
    });
}

// The map of a request that is done, with its names and values
pub(crate) fn give_back(mut map: StringMap) {
    let capacity = map.capacity();
    if capacity == 0 {
        return;
    }
    let _ = STRINGS.try_with(|strings| {
        if let Ok(mut strings) = strings.try_borrow_mut() {
            for (name, value) in map.drain() {
                for mut string in [name, value] {
                    let capacity = string.capacity();
                    if strings.len() < KEPT_STRINGS
                        && capacity != 0
                        && capacity <= MAX_STRING_CAPACITY
                    {
                        string.clear();
                        strings.push(string);
                    }
                }
            }
        }
    });
    if capacity > MAX_MAP_CAPACITY {
        return;
    }
    map.clear();
    let _ = MAPS.try_with(|maps| {
        if let Ok(mut maps) = maps.try_borrow_mut() {
            if maps.len() < KEPT_MAPS {
                maps.push(map);
            }
        }
    });
}
