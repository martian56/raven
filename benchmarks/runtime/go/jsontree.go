package main

import (
	"encoding/json"
	"fmt"
	"strings"
)

func main() {
	parts := make([]string, 0, 200000)
	for i := 0; i < 200000; i++ {
		parts = append(parts, fmt.Sprintf(`{"id": %d, "name": "user%d", "score": %d.5, "active": true, "tags": ["a", "b%d"]}`, i, i, i%100, i%7))
	}
	doc := "[" + strings.Join(parts, ",") + "]"
	total := 0
	for r := 0; r < 3; r++ {
		var tree []any
		_ = json.Unmarshal([]byte(doc), &tree)
		out, _ := json.Marshal(tree)
		total += len(tree) + len(out)
	}
	fmt.Println(total)
}
