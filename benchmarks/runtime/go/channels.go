package main

import (
	"fmt"
	"sync"
)

func main() {
	producers, per := 4, 250000
	ch := make(chan int, 256)
	sums := make(chan int, producers)
	var wg sync.WaitGroup
	wg.Add(producers)
	for p := 0; p < producers; p++ {
		go func() {
			for i := 0; i < per; i++ {
				ch <- i
			}
			wg.Done()
		}()
	}
	for c := 0; c < producers; c++ {
		go func() {
			s := 0
			for i := 0; i < per; i++ {
				s += <-ch
			}
			sums <- s
		}()
	}
	total := 0
	for c := 0; c < producers; c++ {
		total += <-sums
	}
	wg.Wait()

	ping, pong := make(chan int), make(chan int)
	rounds := 100000
	go func() {
		for i := 0; i < rounds; i++ {
			pong <- (<-ping) + 1
		}
	}()
	v := 0
	for i := 0; i < rounds; i++ {
		ping <- v
		v = <-pong
	}
	fmt.Println(total + v)
}
