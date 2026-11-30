use super::{Block, Sample, StationId, source};
use chrono::NaiveDate;
use miniseed_rs::{MseedReader, Samples};
use std::io::Read;

const EARTHSCOPE_DATASELECT: &str = "https://service.earthscope.org/fdsnws/dataselect/1/query";
const ORFEUS_DATASELECT: &str = "https://www.orfeus-eu.org/fdsnws/dataselect/1/query";
const MINISEED_LIMIT: u64 = 16 * 1024 * 1024;

pub(super) fn load(
    station: &StationId,
    from: i64,
    to: i64,
    mut send: impl FnMut(Block) -> bool,
) -> Result<Option<&'static str>, String> {
    let earthscope = load_earthscope(station, from, to, &mut send);
    if matches!(earthscope, Ok(true)) {
        return Ok(Some("EarthScope waveform archive"));
    }
    match load_orfeus(station, from, to, &mut send) {
        Ok(true) => Ok(Some("ORFEUS waveform archive")),
        Ok(false) => match earthscope {
            Ok(false) => Ok(None),
            Err(err) => Err(err),
            Ok(true) => unreachable!(),
        },
        Err(orfeus_err) => match earthscope {
            Ok(false) => Ok(None),
            Err(_) => Err(orfeus_err),
            Ok(true) => unreachable!(),
        },
    }
}

fn utc(time: i64) -> String {
    chrono::DateTime::from_timestamp_millis(time)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn load_earthscope(
    station: &StationId,
    from: i64,
    to: i64,
    send: &mut impl FnMut(Block) -> bool,
) -> Result<bool, String> {
    let request = source::client()?
        .get(EARTHSCOPE_DATASELECT)
        .query(&[
            ("net", station.network.as_str()),
            ("sta", station.code.as_str()),
            ("loc", "*"),
            ("cha", "?HZ,?NZ"),
            ("start", &utc(from)),
            ("end", &utc(to)),
            ("format", "geocsv.tspair"),
            ("nodata", "204"),
        ]);
    let body = source::read(request, "EarthScope waveforms")?;
    Ok(parse(&body, station, send))
}

fn load_orfeus(
    station: &StationId,
    from: i64,
    to: i64,
    send: &mut impl FnMut(Block) -> bool,
) -> Result<bool, String> {
    let response = source::client()?
        .get(ORFEUS_DATASELECT)
        .query(&[
            ("net", station.network.as_str()),
            ("sta", station.code.as_str()),
            ("loc", "*"),
            ("cha", "?HZ,?NZ"),
            ("start", &utc(from)),
            ("end", &utc(to)),
            ("nodata", "204"),
        ])
        .send()
        .map_err(|error| format!("ORFEUS waveforms request failed: {error}"))?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        return Ok(false);
    }
    let response = response
        .error_for_status()
        .map_err(|error| format!("ORFEUS waveforms request failed: {error}"))?;
    let mut bytes = Vec::new();
    response
        .take(MINISEED_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("ORFEUS waveforms response could not be read: {error}"))?;
    if bytes.len() as u64 > MINISEED_LIMIT {
        return Err("ORFEUS waveforms response is too large.".into());
    }
    if bytes.is_empty() {
        return Ok(false);
    }
    Ok(parse_miniseed(&bytes, station, send))
}

fn parse_miniseed(bytes: &[u8], station: &StationId, send: &mut impl FnMut(Block) -> bool) -> bool {
    let mut found = false;
    for decoded in MseedReader::new(bytes) {
        let Ok(mut record) = decoded else {
            continue;
        };
        if record.sample_rate < 0.0 {
            record.sample_rate = -1.0 / record.sample_rate;
        }
        if record.sample_rate <= 0.0 || !record.sample_rate.is_finite() {
            continue;
        }
        if record.network != station.network || record.station != station.code {
            continue;
        }
        if !matches!(record.channel.as_bytes(), [_, b'H' | b'N', b'Z']) {
            continue;
        }
        let t = record.start_time;
        let Some(start) = NaiveDate::from_yo_opt(t.year.into(), t.day.into())
            .and_then(|d| d.and_hms_nano_opt(t.hour.into(), t.minute.into(), t.second.into(), t.nanosecond))
            .map(|dt| dt.and_utc().timestamp_millis())
        else {
            continue;
        };
        let rate = record.sample_rate;
        let values: Vec<f64> = match record.samples {
            Samples::Int(v) => v.into_iter().map(f64::from).collect(),
            Samples::Float(v) => v.into_iter().map(f64::from).collect(),
            Samples::Double(v) => v,
        };
        if values.is_empty() {
            continue;
        }
        let samples: Vec<Sample> = values
            .into_iter()
            .enumerate()
            .map(|(i, x)| (start + (1000. * i as f64 / rate).round() as i64, x))
            .collect();
        found = true;
        if !send(Block {
            channel: format!("{}.{}", record.location, record.channel),
            rate,
            samples,
        }) {
            break;
        }
    }
    found
}

fn parse(text: &str, station: &StationId, mut send: impl FnMut(Block) -> bool) -> bool {
    let mut block: Option<Block> = None;
    let mut found = false;
    for line in text.lines().chain(std::iter::once("# dataset:")) {
        if line.starts_with("# dataset:") {
            if let Some(block) = block
                .take()
                .filter(|b| b.rate > 0.0 && !b.samples.is_empty())
            {
                found = true;
                if !send(block) {
                    break;
                }
            }
        } else if let Some(sid) = line.strip_prefix("# SID:") {
            let mut parts = sid.trim().split('_');
            if let (Some(net), Some(sta), Some(loc), Some(chan), None) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) && net == station.network
                && sta == station.code
                && matches!(chan.as_bytes(), [_, b'H' | b'N', b'Z'])
            {
                block = Some(Block {
                    channel: format!("{loc}.{chan}"),
                    rate: 0.,
                    samples: Vec::new(),
                });
            }
        } else if let Some(b) = &mut block {
            if let Some(rate) = line.strip_prefix("# sample_rate_hz:") {
                b.rate = rate.trim().parse().unwrap_or(0.);
            } else if let Some((time, value)) = line.split_once(',')
                && let Some(t) = source::parse_utc(time.trim())
                && let Ok(v) = value.trim().parse::<f64>()
                && v.is_finite()
            {
                b.samples.push((t.timestamp_millis(), v));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_time_stamped_samples_without_joining_channels() {
        let station = super::super::station("iu.sspa").unwrap();
        let raw = "# dataset: GeoCSV 2.0\n# SID: IU_SSPA_00_BHZ\n# sample_rate_hz: 20\nTime, Sample\n2024-04-05T14:23:40.050Z, -12\n# dataset: GeoCSV 2.0\n# SID: IU_OTHER_00_BHZ\n# sample_rate_hz: 20\n2024-04-05T14:23:40Z, 17";
        let mut blocks = Vec::new();
        assert!(parse(raw, &station, |b| {
            blocks.push(b);
            true
        }));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].channel, "00.BHZ");
        assert_eq!(blocks[0].samples, vec![(1712327020050, -12.)]);
    }

    #[test]
    fn parses_miniseed_vertical_records_and_filters_station_and_channel() {
        use miniseed_rs::{BTime, MseedRecord, NanoTime, encode};
        let station = super::super::station("IU.SSPA").unwrap();
        let t = NanoTime::from_btime(&BTime {
            year: 2024,
            day: 96,
            hour: 14,
            minute: 23,
            second: 40,
            fract: 0,
        });
        let good = MseedRecord::new()
            .with_nslc("IU", "SSPA", "00", "BHZ")
            .with_start_time(t)
            .with_sample_rate(20.0)
            .with_samples(Samples::Int(vec![10, -25, 40]));
        let horiz = MseedRecord::new()
            .with_nslc("IU", "SSPA", "00", "BHN")
            .with_start_time(t)
            .with_sample_rate(20.0)
            .with_samples(Samples::Int(vec![1, 2]));
        let mut raw = encode(&good).unwrap();
        raw.extend_from_slice(&encode(&horiz).unwrap());
        let mut blocks = Vec::new();
        assert!(parse_miniseed(&raw, &station, &mut |b| {
            blocks.push(b);
            true
        }));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].channel, "00.BHZ");
        assert_eq!(blocks[0].samples.len(), 3);
        assert_eq!(blocks[0].samples[1].1, -25.0);
    }

    #[test]
    #[ignore = "downloads the archived April 2024 New Jersey quake"]
    fn fetches_real_quake_trace() {
        let sta = super::super::station("IU.SSPA").unwrap();
        let mut count = 0;
        let mut has_deflection = false;
        assert!(
            load(&sta, 1712327010000, 1712327130000, |b| {
                count += b.samples.len();
                has_deflection |= b.samples.windows(2).any(|x| x[0].1 != x[1].1);
                true
            })
            .unwrap()
            .is_some()
        );
        eprintln!("{count} archived samples from IU.SSPA");
        assert!(count > 100 && has_deflection);
    }
}
