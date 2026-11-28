def send(sock, path, ident, size, digest):
    sock.sendall((json.dumps({'id': ident, 'bytes': size, 'sha256': digest}) + '\n').encode())
    with open(path, 'rb') as artifact:
        artifact_size = os.fstat(artifact.fileno()).st_size
        if artifact_size <= 0:
            raise ValueError('empty artifact')
        remaining = size
        while remaining:
            request = min(artifact_size, remaining)
            copied = sock.sendfile(artifact, offset=0, count=request)
            if copied != request:
                raise ValueError(f'short sendfile: {copied} of {request} bytes')
            remaining -= copied
    sock.shutdown(socket.SHUT_WR)
