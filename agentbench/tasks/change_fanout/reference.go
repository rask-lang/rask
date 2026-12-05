// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
	"sync"
	"time"
)

const workers = 8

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

// solve feeds job positions to eight workers. Each result goes into its own
// slot, so the output order is the input order whichever worker finishes first.
func solve(input string) string {
	jobs := parse(input)
	out := make([]string, len(jobs))
	next := make(chan int)
	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := range next {
				out[i] = slow(jobs[i])
			}
		}()
	}
	for i := range jobs {
		next <- i
	}
	close(next)
	wg.Wait()
	return strings.Join(out, "\n")
}
