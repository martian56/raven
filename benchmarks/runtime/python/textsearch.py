def main():
    parts = []
    for i in range(200000):
        parts.append('{"id": %d, "name": "user%d", "tags": ["a", "b"]}' % (i, i))
    doc = "[" + ",".join(parts) + "]"
    total = 0
    for _ in range(5):
        total += len(doc.replace("user", "u"))
        total += len(doc.split(","))
        total += doc.count("user1")
        total += doc.index("user199999")
        n = 0
        for ch in doc:
            if ch == "u":
                n += 1
        total += n
    print(total)


main()
