use std::sync::{Arc, Weak};
use std::cell::RefCell;
use parking_lot::Mutex;
use rusqlite::Connection;
use uuid::Uuid;
use lru::LruCache;
use std::num::NonZeroUsize;

thread_local! {
    /// LRU cache mapping session ID to its connection.
    /// Entries are Weak on purpose: any worker thread that served a session has
    /// one, and `remove` only reaches the calling thread's cache. A strong
    /// reference here kept the SQLite connection, its page cache and its file
    /// handle open on the other threads after the session ended.
    /// `ConnectionManager` owns the connection.
    static CONNECTION_CACHE: RefCell<LruCache<Uuid, Weak<Mutex<Connection>>>> = 
        RefCell::new(LruCache::new(NonZeroUsize::new(32).unwrap()));
}

/// Thread-local connection cache operations
pub struct ThreadLocalConnectionCache;

impl ThreadLocalConnectionCache {
    /// Try to get a connection from the thread-local cache
    #[inline(always)]
    pub fn get(session_id: &Uuid) -> Option<Arc<Mutex<Connection>>> {
        CONNECTION_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            let connection = cache.get(session_id)?.upgrade();
            if connection.is_none() {
                cache.pop(session_id);
            }
            connection
        })
    }
    
    /// Store a connection in the thread-local cache
    #[inline(always)]
    pub fn insert(session_id: Uuid, connection: Arc<Mutex<Connection>>) {
        CONNECTION_CACHE.with(|cache| {
            cache.borrow_mut().put(session_id, Arc::downgrade(&connection));
        })
    }
    
    /// Remove a connection from the thread-local cache
    #[inline(always)]
    pub fn remove(session_id: &Uuid) {
        CONNECTION_CACHE.with(|cache| {
            cache.borrow_mut().pop(session_id);
        })
    }
    
    /// Clear all cached connections for this thread
    pub fn clear() {
        CONNECTION_CACHE.with(|cache| {
            cache.borrow_mut().clear();
        })
    }
    
    /// Get the current size of the cache
    pub fn size() -> usize {
        CONNECTION_CACHE.with(|cache| {
            cache.borrow().len()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_thread_local_cache() {
        ThreadLocalConnectionCache::clear();
        let session = Uuid::new_v4();
        assert!(ThreadLocalConnectionCache::get(&session).is_none());

        let connection = Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
        ThreadLocalConnectionCache::insert(session, connection.clone());
        assert!(ThreadLocalConnectionCache::get(&session).is_some());

        // The owner dropping the connection closes it, whatever thread caches it.
        let closed = Arc::downgrade(&connection);
        drop(connection);
        assert!(closed.upgrade().is_none());
        assert!(ThreadLocalConnectionCache::get(&session).is_none());
        assert_eq!(ThreadLocalConnectionCache::size(), 0);
    }
}