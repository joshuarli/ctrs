import sys
x=0x9E3779B97F4A7C15; M=(1<<64)-1; b=bytearray()
for _ in range(65536):
    x^=(x<<13)&M; x^=x>>7; x^=(x<<17)&M; b.append(x&0xff)
out=sys.stdout.buffer
for _ in range(int(sys.argv[1])): out.write(b)
