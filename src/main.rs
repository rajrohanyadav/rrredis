mod resp;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::{io, thread};

struct Connection<S> {
    stream: S,
    buf: Vec<u8>,
}

impl<S: Read + Write> Connection<S> {
    fn new(stream: S) -> Self {
        Connection {
            stream,
            buf: Vec::new(),
        }
    }

    fn read_value(&mut self) -> io::Result<Option<resp::Value>> {
        loop {
            match resp::parse(&self.buf) {
                Ok((value, consumed)) => {
                    self.buf.drain(..consumed);
                    return Ok(Some(value));
                }
                Err(resp::ParseError::Incomplete) => {
                    let mut tmp = [0u8; 4096];
                    let n = self.stream.read(&mut tmp)?;
                    if n == 0 {
                        if self.buf.is_empty() {
                            return Ok(None);
                        } else {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "incomplete frame",
                            ));
                        }
                    }
                    self.buf.extend_from_slice(&tmp[..n]);
                }
                Err(resp::ParseError::Invalid(e)) => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, e));
                }
            }
        }
    }

    fn write_value(&mut self, value: &resp::Value) -> io::Result<()> {
        self.stream.write_all(&encode_value(value))
    }
}

fn encode_value(v: &resp::Value) -> Vec<u8> {
    let mut out = vec![];
    v.encode(&mut out).expect("writing to a vec cannot fail");
    out
}

fn handle(stream: TcpStream) -> io::Result<()> {
    let mut conn = Connection::new(stream);
    while let Some(_req) = conn.read_value()? {
        conn.write_value(&resp::Value::Simple("PONG".into()))?;
    }
    Ok(())
}

fn serve(listener: TcpListener) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let peer = stream
                    .peer_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_else(|_| "unknown".to_string());
                eprintln!("connected {peer}");
                thread::spawn(move || match handle(stream) {
                    Ok(()) => eprintln!("disconnected {peer}"),
                    Err(e) => eprintln!("connection error {peer}: {e}"),
                });
            }
            Err(e) => eprintln!("connection failed {e}"),
        }
    }
}

fn main() -> io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:6380")?;
    println!("Server listening on port 6380...");
    serve(listener);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Barrier},
        time::Duration,
    };

    struct Fake {
        input: Vec<u8>,
        pos: usize,
        chunk: usize,
        written: Vec<u8>,
    }

    impl Read for Fake {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, std::io::Error> {
            let n = self.chunk.min(buf.len()).min(self.input.len() - self.pos);
            buf[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl Write for Fake {
        fn write(&mut self, b: &[u8]) -> Result<usize, std::io::Error> {
            self.written.extend_from_slice(b);
            Ok(b.len())
        }

        fn flush(&mut self) -> Result<(), std::io::Error> {
            Ok(())
        }
    }

    fn conn(input: &[u8], chunk: usize) -> Connection<Fake> {
        Connection::new(Fake {
            input: input.to_vec(),
            pos: 0,
            chunk,
            written: vec![],
        })
    }

    #[test]
    fn empty_stream_is_clean_eof() {
        assert_eq!(conn(b"", 4096).read_value().unwrap(), None);
    }

    #[test]
    fn truncated_frame_is_unexpected_eof() {
        let frame = b"*1\r\n$4\r\nPING\r\n";
        for i in 1..frame.len() {
            let err = conn(&frame[..i], 4096).read_value().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "prefix {i}")
        }
    }

    #[test]
    fn invalid_input_is_invalid_data() {
        for bad in [&b"?x\r\n"[..], b":abc\r\n", b"$-5\r\n"] {
            let err = conn(bad, 4096).read_value().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{bad:?}");
        }
    }

    #[test]
    fn valid_frame_then_garbage() {
        let mut c = conn(b"+OK\r\n?x\r\n", 4096);
        assert_eq!(
            c.read_value().unwrap(),
            Some(resp::Value::Simple("OK".into()))
        );
        assert_eq!(
            c.read_value().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn second_frame_stays_buffered() {
        let input = b"+A\r\n+B\r\n";
        let mut c = conn(input, input.len());
        c.read_value().unwrap();
        assert_eq!(c.buf, b"+B\r\n"); // consumed A, kept B
        c.read_value().unwrap();
        assert!(c.buf.is_empty());
    }

    #[test]
    fn large_bulk_across_many_reads() {
        let payload: Vec<u8> = (0..100_000).map(|i| i as u8).collect();
        let mut input = format!("${}\r\n", payload.len()).into_bytes();
        input.extend_from_slice(&payload);
        input.extend_from_slice(b"\r\n");
        let mut c = conn(&input, 1000);
        assert_eq!(
            c.read_value().unwrap(),
            Some(resp::Value::Bulk(Some(payload)))
        );
        assert_eq!(c.read_value().unwrap(), None);
    }

    #[test]
    fn write_value_writes_one_reply() {
        let mut c = conn(b"", 1);
        c.write_value(&resp::Value::Simple("PONG".into())).unwrap();
        assert_eq!(c.stream.written, b"+PONG\r\n");
    }

    #[test]
    fn buffer_stays_small_across_many_requests() {
        let input = b"*1\r\n$4\r\nPING\r\n".repeat(10_000);
        let mut c = conn(&input, 4096);
        let mut n = 0;
        while c.read_value().unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 10_000);
        assert!(
            c.buf.capacity() <= 16 * 1024,
            "capacity {}",
            c.buf.capacity()
        );
    }

    #[test]
    fn same_values_for_every_chunk_size() {
        let cases: &[(Vec<u8>, Vec<resp::Value>)] = &[
            (
                b"*1\r\n$4\r\nPING\r\n+OK\r\n$3\r\nfoo\r\n".to_vec(),
                vec![
                    resp::Value::Array(Some(vec![resp::Value::Bulk(Some(b"PING".to_vec()))])),
                    resp::Value::Simple("OK".into()),
                    resp::Value::Bulk(Some(b"foo".to_vec())),
                ],
            ),
            (
                b"$4\r\na\r\nb\r\n".to_vec(),
                vec![resp::Value::Bulk(Some(b"a\r\nb".to_vec()))],
            ),
            (
                b"$4\r\n\0\xff\r\n\r\n".to_vec(),
                vec![resp::Value::Bulk(Some(vec![0, 255, 13, 10]))],
            ),
            (
                b"$-1\r\n*-1\r\n".to_vec(),
                vec![resp::Value::Bulk(None), resp::Value::Array(None)],
            ),
            (
                b"*2\r\n*1\r\n:1\r\n*0\r\n".to_vec(),
                vec![resp::Value::Array(Some(vec![
                    resp::Value::Array(Some(vec![resp::Value::Integer(1)])),
                    resp::Value::Array(Some(vec![])),
                ]))],
            ),
            (vec![], vec![]),
        ];
        for (input, expected) in cases {
            for chunk in [1, 2, 3, 7, input.len()] {
                let mut conn = Connection::new(Fake {
                    input: input.clone(),
                    pos: 0,
                    chunk,
                    written: vec![],
                });
                let mut got = vec![];
                while let Some(v) = conn.read_value().unwrap() {
                    got.push(v);
                }
                assert_eq!(&got, expected, "testcase {input:?}, chunk size {chunk}");
            }
        }
    }

    fn spawn_server() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || serve(listener));
        addr
    }

    #[test]
    fn handle_returns_ok_on_immediate_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        drop(TcpStream::connect(addr).unwrap()); // connect, then close at once
        let (stream, _) = listener.accept().unwrap();

        assert!(handle(stream).is_ok());
    }

    #[test]
    fn server_accepts_next_client_after_one_disconnects() {
        let addr = spawn_server();

        drop(TcpStream::connect(addr).unwrap()); // connect, then close at once

        let mut second = TcpStream::connect(addr).unwrap();
        second.write_all(b"*1\r\n$4\r\nPING\r\n").unwrap();
        let mut got = [0u8; 7];
        second.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"+PONG\r\n");
    }

    #[test]
    fn twenty_clients_each_get_their_pong() {
        const N: usize = 20;
        let addr = spawn_server();
        let barrier = Arc::new(Barrier::new(N));

        let handles: Vec<_> = (0..N)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let mut c = TcpStream::connect(addr).unwrap();
                    c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

                    barrier.wait();

                    c.write_all(b"*1\r\n$4\r\nPING\r\n").unwrap();
                    let mut got = vec![0u8; 7];
                    c.read_exact(&mut got).unwrap();
                    assert_eq!(&got, b"+PONG\r\n");
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn server_survives_client_that_sends_garbage() {
        let addr = spawn_server();

        {
            let mut rude = TcpStream::connect(addr).unwrap();
            rude.write_all(&[7u8; 64 * 1024]).unwrap();
        }

        thread::sleep(Duration::from_millis(100));

        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        c.write_all(b"*1\r\n$4\r\nPING\r\n").unwrap();
        let mut got = [0u8; 7];
        c.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"+PONG\r\n");
    }

    #[test]
    fn server_survives_client_that_drops_mid_frame() {
        let addr = spawn_server();

        {
            let mut rude = TcpStream::connect(addr).unwrap();
            rude.write_all(b"*1\r\n$4\r\nPI").unwrap();
        } // dropped here: the socket closes with half a frame sent

        thread::sleep(Duration::from_millis(100));

        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        c.write_all(b"*1\r\n$4\r\nPING\r\n").unwrap();
        let mut got = [0u8; 7];
        c.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"+PONG\r\n");
    }
}
