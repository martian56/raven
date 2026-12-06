package main

import (
	"fmt"
	"sync"
)

type box struct{ n int }

func main() {
	workers, per := 8, 500000
	locks := make([]*sync.Mutex, workers)
	boxes := make([]*box, workers)
	for w := range locks {
		locks[w] = &sync.Mutex{}
		boxes[w] = &box{}
	}
	var wg sync.WaitGroup
	wg.Add(workers)
	for w := 0; w < workers; w++ {
		go func(m *sync.Mutex, b *box) {
			for i := 0; i < per; i++ {
				m.Lock()
				b.n++
				m.Unlock()
			}
			wg.Done()
		}(locks[w], boxes[w])
	}
	wg.Wait()
	total := 0
	for _, b := range boxes {
		total += b.n
	}
	fmt.Println(total)
}
