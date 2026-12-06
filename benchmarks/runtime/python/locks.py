import threading

workers, per = 8, 500000
locks = [threading.Lock() for _ in range(workers)]
boxes = [[0] for _ in range(workers)]


def run(m, b):
    for _ in range(per):
        with m:
            b[0] += 1


threads = [threading.Thread(target=run, args=(locks[w], boxes[w])) for w in range(workers)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print(sum(b[0] for b in boxes))
