use super::{DEVELOPER_ID_BASE, PeerPolicy, requirement_for_policy};

#[test]
fn requirement_for_policy_binds_developer_id_and_rejects_malformed_inputs() {
    assert!(
        !PeerPolicy::SameUid.requires_code_signing(),
        "SameUid should use the UID-only fast path"
    );
    assert!(
        !PeerPolicy::Uid(501).requires_code_signing(),
        "Uid should use the UID-only fast path"
    );
    assert_eq!(
        requirement_for_policy(&PeerPolicy::SameUid),
        None,
        "SameUid must not generate a code-signing requirement"
    );

    let team = requirement_for_policy(&PeerPolicy::RequireTeamId("ABCDE12345".to_owned()))
        .expect("valid team id builds requirement");
    assert_eq!(
        team,
        format!(r#"{DEVELOPER_ID_BASE} and certificate leaf[subject.OU] = "ABCDE12345""#),
        "Team ID policy must bind Developer ID OIDs and subject.OU"
    );

    let signing = requirement_for_policy(&PeerPolicy::RequireSigningId {
        team_id: "ABCDE12345".to_owned(),
        signing_id: "dev.example.tool".to_owned(),
    })
    .expect("valid signing policy builds requirement");
    assert_eq!(
        signing,
        format!(
            r#"{DEVELOPER_ID_BASE} and certificate leaf[subject.OU] = "ABCDE12345" and identifier "dev.example.tool""#
        ),
        "signing policy must bind Team ID and identifier"
    );

    let ent = requirement_for_policy(&PeerPolicy::RequireEntitlement {
        team_id: "ABCDE12345".to_owned(),
        entitlement: "com.apple.security.app-sandbox".to_owned(),
    })
    .expect("valid entitlement policy builds requirement");
    assert_eq!(
        ent,
        format!(
            r#"{DEVELOPER_ID_BASE} and certificate leaf[subject.OU] = "ABCDE12345" and entitlement["com.apple.security.app-sandbox"] = true"#
        ),
        "entitlement policy must bind Team ID and require boolean true"
    );

    let cdhash = requirement_for_policy(&PeerPolicy::RequireCdHash(vec![0xab; 20]))
        .expect("valid SHA-1 cdhash builds requirement");
    assert_eq!(
        cdhash,
        format!(r#"{DEVELOPER_ID_BASE} and cdhash H"abababababababababababababababababababab""#),
        "CDHash policy must encode exact hex digest"
    );

    assert_eq!(
        requirement_for_policy(&PeerPolicy::RequireTeamId(String::new())),
        None,
        "empty Team ID must be rejected"
    );
    assert_eq!(
        requirement_for_policy(&PeerPolicy::RequireTeamId(r#"A" or true"#.to_owned())),
        None,
        "Team ID with quotes/spaces must be rejected"
    );
    assert_eq!(
        requirement_for_policy(&PeerPolicy::RequireSigningId {
            team_id: "ABCDE12345".to_owned(),
            signing_id: r#"bad"id"#.to_owned(),
        }),
        None,
        "signing ID with quotes must be rejected"
    );
    assert_eq!(
        requirement_for_policy(&PeerPolicy::RequireEntitlement {
            team_id: "ABCDE12345".to_owned(),
            entitlement: String::new(),
        }),
        None,
        "empty entitlement must be rejected"
    );
    assert_eq!(
        requirement_for_policy(&PeerPolicy::RequireCdHash(vec![0_u8; 4])),
        None,
        "non-SHA1/SHA256 CDHash must be rejected"
    );
}
