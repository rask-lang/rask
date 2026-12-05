// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

// Subscriber is one name on one topic, with an inbox for that topic.
type Subscriber struct {
	name  string
	inbox []string
}

// Broker keeps a list of subscribers per topic.
type Broker struct {
	topics map[string][]*Subscriber
}

func NewBroker() *Broker {
	return &Broker{topics: map[string][]*Subscriber{}}
}

func (b *Broker) find(topic, name string) *Subscriber {
	for _, s := range b.topics[topic] {
		if s.name == name {
			return s
		}
	}
	return nil
}

func (b *Broker) subscribe(topic, name string) string {
	if b.find(topic, name) != nil {
		return "error: " + name + " already subscribed to " + topic
	}
	b.topics[topic] = append(b.topics[topic], &Subscriber{name: name})
	return ""
}

func (b *Broker) publish(topic, text string) int {
	subs := b.topics[topic]
	for _, s := range subs {
		s.inbox = append(s.inbox, text)
	}
	return len(subs)
}

func (b *Broker) read(topic, name string) (string, bool) {
	s := b.find(topic, name)
	if s == nil {
		return "", false
	}
	if len(s.inbox) == 0 {
		return "(none)", true
	}
	items := strings.Join(s.inbox, " ")
	s.inbox = nil
	return items, true
}

func (b *Broker) subscribers(topic string) string {
	var names []string
	for _, s := range b.topics[topic] {
		names = append(names, s.name)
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
		case "publish":
			out = append(out, "delivered "+strconv.Itoa(broker.publish(w[1], w[2])))
		case "read":
			if items, ok := broker.read(w[1], w[2]); ok {
				out = append(out, items)
			} else {
				err = "error: " + w[2] + " is not subscribed to " + w[1]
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
