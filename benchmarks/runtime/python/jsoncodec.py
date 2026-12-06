import json


def main():
    items = []
    for i in range(200000):
        items.append({"id": i, "name": "item number %d" % i, "price": i * 1.5, "tags": ["a", "b%d" % (i % 10)]})
    total = 0
    for _ in range(3):
        text = json.dumps(items, separators=(",", ":"))
        back = json.loads(text)
        total += len(text) + len(back)
    print(total)


main()
