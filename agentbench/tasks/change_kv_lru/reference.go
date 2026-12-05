// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"container/list"
	"sort"
	"strconv"
	"strings"
)

type entry struct {
	key, value string
}

// Store is a key-value store driven by command lines. A list keeps the entries
// from least to most recently used, and the map points into it.
type Store struct {
	items    map[string]*list.Element
	order    *list.List
	capacity int // 0 means unbounded
}

func NewStore() *Store {
	return &Store{items: map[string]*list.Element{}, order: list.New()}
}

// shrink evicts from the cold end until the store fits and returns the keys.
func (s *Store) shrink() []string {
	var evicted []string
	for s.capacity > 0 && len(s.items) > s.capacity {
		front := s.order.Front()
		e := s.order.Remove(front).(*entry)
		delete(s.items, e.key)
		evicted = append(evicted, e.key)
	}
	return evicted
}

func (s *Store) Set(key, value string) []string {
	if el, ok := s.items[key]; ok {
		el.Value.(*entry).value = value
		s.order.MoveToBack(el)
		return nil
	}
	s.items[key] = s.order.PushBack(&entry{key, value})
	return s.shrink()
}

func (s *Store) Get(key string) (string, bool) {
	el, ok := s.items[key]
	if !ok {
		return "", false
	}
	s.order.MoveToBack(el)
	return el.Value.(*entry).value, true
}

func (s *Store) Del(key string) bool {
	el, ok := s.items[key]
	if !ok {
		return false
	}
	s.order.Remove(el)
	delete(s.items, key)
	return true
}

func (s *Store) Size() int {
	return len(s.items)
}

func (s *Store) Keys() []string {
	keys := make([]string, 0, len(s.items))
	for k := range s.items {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}

func (s *Store) Order() []string {
	var keys []string
	for el := s.order.Front(); el != nil; el = el.Next() {
		keys = append(keys, el.Value.(*entry).key)
	}
	return keys
}

func joinOrEmpty(keys []string) string {
	if len(keys) == 0 {
		return "(empty)"
	}
	return strings.Join(keys, " ")
}

func solve(input string) string {
	store := NewStore()
	var out []string
	evictions := func(keys []string) {
		for _, k := range keys {
			out = append(out, "evict "+k)
		}
	}
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		switch w[0] {
		case "set":
			evictions(store.Set(w[1], w[2]))
		case "get":
			if v, ok := store.Get(w[1]); ok {
				out = append(out, v)
			} else {
				out = append(out, "none")
			}
		case "del":
			if store.Del(w[1]) {
				out = append(out, "deleted")
			} else {
				out = append(out, "absent")
			}
		case "size":
			out = append(out, strconv.Itoa(store.Size()))
		case "keys":
			out = append(out, joinOrEmpty(store.Keys()))
		case "cap":
			store.capacity, _ = strconv.Atoi(w[1])
			evictions(store.shrink())
		case "order":
			out = append(out, joinOrEmpty(store.Order()))
		}
	}
	return strings.Join(out, "\n")
}
