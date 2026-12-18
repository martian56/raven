package main

import (
	"fmt"
	"strings"
)

func main() {
	parts := make([]string, 0, 200000)
	for i := 0; i < 200000; i++ {
		parts = append(parts, fmt.Sprintf(`{"id": %d, "name": "user%d", "tags": ["a", "b"]}`, i, i))
	}
	doc := "[" + strings.Join(parts, ",") + "]"
	total := 0
	for r := 0; r < 5; r++ {
		total += len(strings.ReplaceAll(doc, "user", "u"))
		total += len(strings.Split(doc, ","))
		total += strings.Count(doc, "user1")
		total += strings.Index(doc, "user199999")
		n := 0
		for _, ch := range doc {
			if ch == 'u' {
				n++
			}
		}
		total += n
	}
	fmt.Println(total)
}
