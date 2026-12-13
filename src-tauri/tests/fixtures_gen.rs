//! The benchmark fixtures are deterministic and have the requested sizes (P2-01).

#[path = "fixtures/gen.rs"]
mod gen;

#[test]
fn same_seed_gives_the_same_bytes_and_the_requested_counts() {
    assert_eq!(gen::m3u(gen::S, gen::SEED), gen::m3u(gen::S, gen::SEED));
    let mut a = Vec::new();
    assert_eq!(gen::write_xmltv(&mut a, gen::S, gen::SEED).unwrap(), gen::S.epg);
    assert_eq!(a, gen::xmltv(gen::S, gen::SEED));
    let text = gen::m3u(gen::S, gen::SEED);
    assert_eq!(text.matches("/live/").count(), gen::S.channels);
    assert_eq!(text.matches("/movie/").count() + text.matches("/series/").count(), gen::S.vod);
    // multibyte and right-to-left names are present
    assert!(text.contains("ニュース") || text.contains("映画"));
    assert!(text.contains("أخبار") || text.contains("חדשות"));
}
