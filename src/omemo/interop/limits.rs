use super::*;

fn flood<A: Party, B: Party>(count: u32) -> (A, B, Vec<Msg>) {
    let (mut alice, bob) = established::<A, B>();
    let remote = bob.address();
    let msgs = (0..count)
        .map(|i| alice.encrypt(&remote, &i.to_be_bytes()))
        .collect();
    (alice, bob, msgs)
}

#[test]
fn skipped_keys_are_capped_and_oldest_are_dropped() {
    let (alice, mut bob, msgs) = flood::<Native, Native>(2600);
    let from = alice.address();
    let last = msgs.last().unwrap();
    assert!(bob.decrypt(&from, last).is_ok());

    assert!(
        bob.decrypt(&from, &msgs[0]).is_err(),
        "keys beyond the cap must be evicted, oldest first"
    );
    assert!(bob.decrypt(&from, &msgs[2598]).is_ok());
}

#[test]
fn skipped_keys_cap_matches_the_oracle() {
    let (alice, mut bob, msgs) = flood::<Oracle, Native>(2600);
    let from = alice.address();
    assert!(bob.decrypt(&from, msgs.last().unwrap()).is_ok());
    assert!(bob.decrypt(&from, &msgs[0]).is_err());
    assert!(bob.decrypt(&from, &msgs[2598]).is_ok());
}

#[test]
fn jump_beyond_the_forward_limit_is_rejected_without_state_change() {
    let (alice, mut bob, msgs) = flood::<Native, Native>(25_003);
    let from = alice.address();
    let before = bob.store.sessions.clone();
    assert!(bob.decrypt(&from, msgs.last().unwrap()).is_err());
    assert_eq!(bob.store.sessions, before);
    assert!(bob.decrypt(&from, &msgs[0]).is_ok());
}

fn second_jump_keeps_the_newest_earlier_skipped_keys<B: Party>() {
    let (alice, mut bob, msgs) = flood::<Native, B>(3001);
    let from = alice.address();
    assert!(bob.decrypt(&from, &msgs[1500]).is_ok());
    assert!(bob.decrypt(&from, &msgs[3000]).is_ok());

    assert!(bob.decrypt(&from, &msgs[998]).is_err());
    assert!(bob.decrypt(&from, &msgs[999]).is_ok());
    assert!(bob.decrypt(&from, &msgs[1499]).is_ok());
    assert!(bob.decrypt(&from, &msgs[2999]).is_ok());
}

#[test]
fn second_jump_eviction_matches_the_oracle() {
    second_jump_keeps_the_newest_earlier_skipped_keys::<Oracle>();
    second_jump_keeps_the_newest_earlier_skipped_keys::<Native>();
}
