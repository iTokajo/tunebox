mod auth;
mod eq;
mod player;
mod resolver;
mod ring;
mod stream;

fn main() -> anyhow::Result<()> {
    let id = std::env::args().nth(1).unwrap_or_else(|| "dQw4w9WgXcQ".into());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        .build()
        .into();
    let r = resolver::Resolver::new(None);
    let t = std::time::Instant::now();
    let url = r.resolve(&id)?;
    eprintln!("resolved in {:?}", t.elapsed());
    let p = player::Player::new(agent, |e| eprintln!("event: {e:?}"))?;
    p.set_volume(0.35);
    p.send(player::Command::Load { url, start_paused: false });
    std::thread::sleep(std::time::Duration::from_secs(4));
    eprintln!("pos {:.2}", p.position());
    p.send(player::Command::Seek(120.0));
    std::thread::sleep(std::time::Duration::from_secs(3));
    eprintln!("pos after seek {:.2}", p.position());
    p.eq.set_enabled(true);
    p.eq.set_gain(0, 10.0);
    p.eq.set_gain(1, 10.0);
    std::thread::sleep(std::time::Duration::from_secs(3));
    eprintln!("pos {:.2}", p.position());
    Ok(())
}
