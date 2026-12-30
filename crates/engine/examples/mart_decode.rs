//! Isolate in-memory Parquet to Arrow time. Input: u64 LE length then file bytes.
use datafusion::parquet::arrow::{ProjectionMask, arrow_reader::ParquetRecordBatchReaderBuilder};
use std::io::{BufRead, Read};
use std::time::{Duration, Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = std::io::stdin().lock();
    let (mut files, mut rows, mut elapsed) = (0u64, 0u64, Duration::ZERO);
    while !input.fill_buf()?.is_empty() {
        let mut len = [0; 8];
        input.read_exact(&mut len)?;
        let n = u64::from_le_bytes(len);
        assert!((1..=256 << 20).contains(&n));
        let mut data = vec![0; n as usize];
        input.read_exact(&mut data)?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(data))?;
        let indices = ["ID", "SOLD_MONTH", "CATEGORY", "NET_SALES"]
            .map(|s| builder.schema().index_of(s))
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        let mask = ProjectionMask::roots(builder.parquet_schema(), indices);
        let start = Instant::now();
        for batch in builder
            .with_projection(mask)
            .with_batch_size(1024)
            .build()?
        {
            rows += std::hint::black_box(batch?).num_rows() as u64;
        }
        elapsed += start.elapsed();
        files += 1;
    }
    println!("{files} {rows} {}", elapsed.as_micros());
    Ok(())
}
