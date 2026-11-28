use std::io::Read;
struct Rep{block:Vec<u8>,left:u64,pos:usize}
impl Read for Rep{fn read(&mut self,b:&mut [u8])->std::io::Result<usize>{if self.left==0{return Ok(0)}let n=b.len().min(self.block.len()-self.pos).min(self.left as usize);b[..n].copy_from_slice(&self.block[self.pos..self.pos+n]);self.pos=(self.pos+n)%self.block.len();self.left-=n as u64;Ok(n)}}
fn main(){let mut x:u64=0x9E3779B97F4A7C15;let block:Vec<u8>=(0..65536).map(|_|{x^=x<<13;x^=x>>7;x^=x<<17;x as u8}).collect();
let total:u64=std::env::args().nth(1).unwrap().parse().unwrap();
let t=std::time::Instant::now();
let v=ruzstd::encoding::compress_to_vec(Rep{block,left:total,pos:0},ruzstd::encoding::CompressionLevel::Fastest);
println!("{} -> {} in {:?}",total,v.len(),t.elapsed());
let t=std::time::Instant::now();let mut d=ruzstd::decoding::StreamingDecoder::new(&v[..]).unwrap();let n=std::io::copy(&mut d,&mut std::io::sink()).unwrap();println!("dec {} in {:?}",n,t.elapsed());}
