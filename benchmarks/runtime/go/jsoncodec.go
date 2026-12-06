package main

import (
	"encoding/json"
	"fmt"
)

type Item struct {
	ID    int      `json:"id"`
	Name  string   `json:"name"`
	Price float64  `json:"price"`
	Tags  []string `json:"tags"`
}

func main() {
	items := make([]Item, 0, 200000)
	for i := 0; i < 200000; i++ {
		items = append(items, Item{i, fmt.Sprintf("item number %d", i), float64(i) * 1.5, []string{"a", fmt.Sprintf("b%d", i%10)}})
	}
	total := 0
	for r := 0; r < 3; r++ {
		text, _ := json.Marshal(items)
		var back []Item
		_ = json.Unmarshal(text, &back)
		total += len(text) + len(back)
	}
	fmt.Println(total)
}
