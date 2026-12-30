// SPDX-License-Identifier: (MIT OR Apache-2.0)
// A chat server over simulated connections. Each input line is one client's
// connection: `<user>: <command>; <command>; ...`. Every command arrives
// through `receive`, which waits as a network read would, and then changes
// the server's rooms and users.
//
// Every connection gets its own goroutine, so all their waits overlap. The
// server sits behind one mutex, taken only to apply a command that has
// already arrived, never across a wait.
package main

import (
	"fmt"
	"sort"
	"strings"
	"sync"
	"time"
)

type Room struct {
	members  map[string]bool
	messages int64
	words    int64
}

type User struct {
	said     int64
	rejected int64
	likes    int64
}

type Server struct {
	mu    sync.Mutex
	rooms map[string]*Room
	users map[string]*User
}

type Connection struct {
	user     string
	commands []string
}

// receive stands in for reading one request off the network: about 40ms each.
func receive(command string) string {
	time.Sleep(40 * time.Millisecond)
	return command
}

func parse(input string) []Connection {
	var out []Connection
	for _, line := range strings.Split(input, "\n") {
		halves := strings.Split(line, ":")
		if len(halves) != 2 {
			continue
		}
		var commands []string
		for _, part := range strings.Split(halves[1], ";") {
			if c := strings.TrimSpace(part); c != "" {
				commands = append(commands, c)
			}
		}
		out = append(out, Connection{user: strings.TrimSpace(halves[0]), commands: commands})
	}
	return out
}

func NewServer() *Server {
	return &Server{rooms: map[string]*Room{}, users: map[string]*User{}}
}

// user returns the user's record, made on first sight.
func (s *Server) user(name string) *User {
	u, ok := s.users[name]
	if !ok {
		u = &User{}
		s.users[name] = u
	}
	return u
}

func (s *Server) handle(name, command string) {
	me := s.user(name)
	w := strings.Fields(command)
	if len(w) < 2 {
		me.rejected++
		return
	}
	target := w[1]
	switch w[0] {
	case "join":
		room, ok := s.rooms[target]
		if !ok {
			room = &Room{members: map[string]bool{}}
			s.rooms[target] = room
		}
		room.members[name] = true
	case "leave":
		if room, ok := s.rooms[target]; ok {
			delete(room.members, name)
		}
	case "say":
		if room, ok := s.rooms[target]; ok && room.members[name] {
			room.messages++
			room.words += int64(len(w) - 2)
			me.said++
		} else {
			me.rejected++
		}
	case "like":
		if target == name {
			me.rejected++
		} else {
			s.user(target).likes++
		}
	default:
		me.rejected++
	}
}

func (s *Server) report() string {
	lines := []string{"rooms"}
	var rooms []string
	for r := range s.rooms {
		rooms = append(rooms, r)
	}
	sort.Strings(rooms)
	for _, r := range rooms {
		room := s.rooms[r]
		lines = append(lines, fmt.Sprintf("%s members=%d messages=%d words=%d",
			r, len(room.members), room.messages, room.words))
	}
	lines = append(lines, "users")
	var users []string
	for u := range s.users {
		users = append(users, u)
	}
	sort.Strings(users)
	for _, u := range users {
		user := s.users[u]
		lines = append(lines, fmt.Sprintf("%s said=%d rejected=%d likes=%d",
			u, user.said, user.rejected, user.likes))
	}
	return strings.Join(lines, "\n")
}

func serve(server *Server, conn Connection) {
	for _, c := range conn.commands {
		command := receive(c)
		server.mu.Lock()
		server.handle(conn.user, command)
		server.mu.Unlock()
	}
}

func solve(input string) string {
	server := NewServer()
	var wg sync.WaitGroup
	for _, conn := range parse(input) {
		wg.Add(1)
		go func(conn Connection) {
			defer wg.Done()
			serve(server, conn)
		}(conn)
	}
	wg.Wait()
	return server.report()
}
