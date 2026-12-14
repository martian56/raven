import queue
import threading


def main():
    producers, per = 4, 250000
    ch = queue.Queue(256)
    sums = queue.Queue()

    def produce():
        for i in range(per):
            ch.put(i)

    def consume():
        s = 0
        for _ in range(per):
            s += ch.get()
        sums.put(s)

    threads = [threading.Thread(target=produce) for _ in range(producers)]
    threads += [threading.Thread(target=consume) for _ in range(producers)]
    for t in threads:
        t.start()
    total = sum(sums.get() for _ in range(producers))
    for t in threads:
        t.join()

    ping, pong = queue.Queue(1), queue.Queue(1)
    rounds = 100000

    def bounce():
        for _ in range(rounds):
            pong.put(ping.get() + 1)

    threading.Thread(target=bounce).start()
    v = 0
    for _ in range(rounds):
        ping.put(v)
        v = pong.get()
    print(total + v)


main()
