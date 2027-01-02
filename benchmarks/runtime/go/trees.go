package main

import "fmt"

// A leaf is nil: no version of this program allocates its leaves.
type T struct{ l, r *T }

func mk(d int) *T {
	if d == 0 {
		return nil
	}
	return &T{mk(d - 1), mk(d - 1)}
}

func check(t *T) int {
	if t == nil {
		return 1
	}
	return 1 + check(t.l) + check(t.r)
}

func main() {
	total := 0
	for i := 0; i < 40; i++ {
		total += check(mk(16))
	}
	fmt.Println(total)
}
