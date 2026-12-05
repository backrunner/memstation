package cache

import (
	"container/list"
	"sync"
	"time"
)

// LRU is a bounded, thread-safe in-memory LRU cache with per-entry TTL.
type LRU[K comparable, V any] struct {
	mu         sync.Mutex
	maxEntries int
	ttl        time.Duration
	now        func() time.Time
	list       *list.List
	items      map[K]*list.Element
}

type lruEntry[K comparable, V any] struct {
	key       K
	value     V
	expiresAt time.Time
}

// NewLRU constructs a bounded LRU cache. maxEntries defaults to 1024 if <= 0.
// A non-positive ttl disables time-based expiration.
func NewLRU[K comparable, V any](maxEntries int, ttl time.Duration) *LRU[K, V] {
	if maxEntries <= 0 {
		maxEntries = 1024
	}
	return &LRU[K, V]{
		maxEntries: maxEntries,
		ttl:        ttl,
		now:        time.Now,
		list:       list.New(),
		items:      make(map[K]*list.Element, min(maxEntries, 256)),
	}
}

func (c *LRU[K, V]) Get(key K) (V, bool) {
	var zero V
	if c == nil {
		return zero, false
	}
	c.mu.Lock()
	defer c.mu.Unlock()

	elem, ok := c.items[key]
	if !ok {
		return zero, false
	}
	entry := elem.Value.(*lruEntry[K, V])
	if !entry.expiresAt.IsZero() && c.now().After(entry.expiresAt) {
		c.list.Remove(elem)
		delete(c.items, key)
		return zero, false
	}
	c.list.MoveToFront(elem)
	return entry.value, true
}

func (c *LRU[K, V]) Set(key K, value V) {
	if c == nil {
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()

	var exp time.Time
	if c.ttl > 0 {
		exp = c.now().Add(c.ttl)
	}
	if elem, ok := c.items[key]; ok {
		entry := elem.Value.(*lruEntry[K, V])
		entry.value = value
		entry.expiresAt = exp
		c.list.MoveToFront(elem)
		return
	}
	elem := c.list.PushFront(&lruEntry[K, V]{
		key:       key,
		value:     value,
		expiresAt: exp,
	})
	c.items[key] = elem
	for c.list.Len() > c.maxEntries {
		oldest := c.list.Back()
		if oldest == nil {
			break
		}
		c.list.Remove(oldest)
		delete(c.items, oldest.Value.(*lruEntry[K, V]).key)
	}
}

func (c *LRU[K, V]) Clear() {
	if c == nil {
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	c.list.Init()
	clear(c.items)
}

func (c *LRU[K, V]) Len() int {
	if c == nil {
		return 0
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.items)
}
