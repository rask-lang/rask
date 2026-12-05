// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
	"time"
)

// Job is one line of input.
type Job struct {
	name string
	size int64
}

// slow stands in for a remote call: every job takes about 100ms.
func slow(job Job) string {
	time.Sleep(100 * time.Millisecond)
	return fmt.Sprintf("%s %d", job.name, job.size*job.size%1000)
}

func parse(input string) []Job {
	var jobs []Job
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		size, _ := strconv.ParseInt(w[1], 10, 64)
		jobs = append(jobs, Job{name: w[0], size: size})
	}
	return jobs
}

func solve(input string) string {
	jobs := parse(input)
	var out []string
	for _, job := range jobs {
		out = append(out, slow(job))
	}
	return strings.Join(out, "\n")
}
