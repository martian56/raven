import json


def main():
    parts = []
    for i in range(200000):
        parts.append('{"id": %d, "name": "user%d", "score": %d.5, "active": true, "tags": ["a", "b%d"]}' % (i, i, i % 100, i % 7))
    doc = "[" + ",".join(parts) + "]"
    total = 0
    for _ in range(3):
        tree = json.loads(doc)
        total += len(tree) + len(json.dumps(tree, separators=(",", ":")))
    print(total)


main()
