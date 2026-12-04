// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"sort"
	"strconv"
	"strings"
)

// Store is a key-value store driven by command lines: set, get, del, size, keys.
type Store struct {
	values map[string]string
}

func NewStore() *Store {
	return &Store{values: map[string]string{}}
}

func (s *Store) Set(key, value string) {
	s.values[key] = value
}

func (s *Store) Get(key string) (string, bool) {
	v, ok := s.values[key]
	return v, ok
}

func (s *Store) Del(key string) bool {
	_, ok := s.values[key]
	delete(s.values, key)
	return ok
}

func (s *Store) Size() int {
	return len(s.values)
}

func (s *Store) Keys() []string {
	keys := make([]string, 0, len(s.values))
	for k := range s.values {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}

func solve(input string) string {
	store := NewStore()
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		switch w[0] {
		case "set":
			store.Set(w[1], w[2])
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
			keys := store.Keys()
			if len(keys) == 0 {
				out = append(out, "(empty)")
			} else {
				out = append(out, strings.Join(keys, " "))
			}
		}
	}
	return strings.Join(out, "\n")
}
