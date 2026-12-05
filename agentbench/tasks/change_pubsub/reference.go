// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

// Inbox belongs to one subscriber; every topic they join lists the same pointer.
type Inbox struct {
	name  string
	items []string
}

type Broker struct {
	inboxes map[string]*Inbox
	topics  map[string][]*Inbox
}

func NewBroker() *Broker {
	return &Broker{inboxes: map[string]*Inbox{}, topics: map[string][]*Inbox{}}
}

func (b *Broker) position(topic, name string) int {
	for i, in := range b.topics[topic] {
		if in.name == name {
			return i
		}
	}
	return -1
}

func (b *Broker) subscribe(topic, name string) string {
	if b.position(topic, name) >= 0 {
		return "error: " + name + " already subscribed to " + topic
	}
	in, ok := b.inboxes[name]
	if !ok {
		in = &Inbox{name: name}
		b.inboxes[name] = in
	}
	b.topics[topic] = append(b.topics[topic], in)
	return ""
}

func (b *Broker) unsubscribe(topic, name string) string {
	i := b.position(topic, name)
	if i < 0 {
		return "error: " + name + " is not subscribed to " + topic
	}
	subs := b.topics[topic]
	b.topics[topic] = append(subs[:i], subs[i+1:]...)
	return ""
}

func (b *Broker) publish(topic, text string) int {
	subs := b.topics[topic]
	for _, in := range subs {
		in.items = append(in.items, topic+":"+text)
	}
	return len(subs)
}

func (b *Broker) read(name string) (string, bool) {
	in, ok := b.inboxes[name]
	if !ok {
		return "", false
	}
	if len(in.items) == 0 {
		return "(none)", true
	}
	items := strings.Join(in.items, " ")
	in.items = nil
	return items, true
}

func (b *Broker) subscribers(topic string) string {
	var names []string
	for _, in := range b.topics[topic] {
		names = append(names, in.name)
	}
	if len(names) == 0 {
		return "(none)"
	}
	return strings.Join(names, " ")
}

func solve(input string) string {
	broker := NewBroker()
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		err := ""
		switch w[0] {
		case "subscribe":
			err = broker.subscribe(w[1], w[2])
		case "unsubscribe":
			err = broker.unsubscribe(w[1], w[2])
		case "publish":
			out = append(out, "delivered "+strconv.Itoa(broker.publish(w[1], w[2])))
		case "read":
			if items, ok := broker.read(w[1]); ok {
				out = append(out, items)
			} else {
				err = "error: unknown " + w[1]
			}
		case "subscribers":
			out = append(out, broker.subscribers(w[1]))
		}
		if err != "" {
			out = append(out, err)
		}
	}
	return strings.Join(out, "\n")
}
