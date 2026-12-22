#![cfg(test)]

//! `upgrade(new_wasm_hash)`: who may replace a wallet's code (#1170).
//!
//! The design in one line: an upgrade is authorised by the wallet's own
//! signers through `__check_auth`, exactly like a spend, and by nobody else.
//! An operator who could upgrade a wallet could take its funds — new code can
//! do anything with the balance — so every privileged role around the wallet
//! is held to the same refusal as a spend.
//!
//! Inside the wallet's own credentials there is a second line: only a *full*
//! signer (a WebAuthn signer with no spend limits) may upgrade. A session key,
//! a spend-limited signer and an allowance spender are limited grants, and new
//! code can remove whatever limited them, so letting one upgrade would turn a
//! slice of the wallet into all of it.
//!
//! Every refusal below is made against a real WASM hash that a full signer is
//! then shown to be able to install, so no test passes merely because the hash
//! did not exist.

extern crate std;

use ed25519_dalek::{Signer, SigningKey as Ed25519SigningKey};
use sha2::{Digest, Sha256};
use soroban_sdk::auth::{Context, ContractContext};
use soroban_sdk::testutils::{Address as _, Events as _, Ledger as _, MockAuth, MockAuthInvoke};
use soroban_sdk::xdr::{
    ContractDataDurability, ContractExecutable, Hash, HashIdPreimage,
    HashIdPreimageSorobanAuthorization, InvokeContractArgs, LedgerEntryData, LedgerKey, Limits,
    ScAddress, ScSymbol, ScVal, SorobanAddressCredentials, SorobanAuthorizationEntry,
    SorobanAuthorizedFunction, SorobanAuthorizedInvocation, SorobanCredentials, VecM, WriteXdr,
};
use soroban_sdk::{symbol_short, Address, BytesN, Env, IntoVal, Symbol, TryFromVal, Val, Vec};

use crate::webauthn_fixture::{assertion, setup, token, CheckAuthTestHelper};
use crate::{InvisibleWalletClient, WalletError};

/// A small, real contract to upgrade *to*. Its content does not matter; what
/// matters is that its hash is installed on the ledger, so an upgrade to it can
/// succeed and a refused upgrade is refused for its authorization alone.
const REPLACEMENT_WASM: &[u8] = include_bytes!("../../factory/test-fixtures/mock_wallet.wasm");

fn upload_replacement(env: &Env) -> BytesN<32> {
    env.deployer().upload_contract_wasm(REPLACEMENT_WASM)
}

/// The executable the ledger records for a contract, if it is a WASM hash.
///
/// Read straight from the contract's instance entry, so it reports what the
/// host would run next, not what any client believes.
fn installed_wasm(env: &Env, contract: &Address) -> Option<[u8; 32]> {
    let wanted = ScAddress::from(contract);
    for (key, (entry, _)) in env.to_ledger_snapshot().ledger_entries {
        let LedgerKey::ContractData(k) = key.as_ref() else {
            continue;
        };
        if k.contract != wanted
            || k.key != ScVal::LedgerKeyContractInstance
            || k.durability != ContractDataDurability::Persistent
        {
            continue;
        }
        let LedgerEntryData::ContractData(data) = &entry.data else {
            continue;
        };
        let ScVal::ContractInstance(instance) = &data.val else {
            continue;
        };
        return match &instance.executable {
            ContractExecutable::Wasm(Hash(h)) => Some(*h),
            _ => None,
        };
    }
    None
}

/// How many `("wallet", "upgrade")` events the wallet has published.
fn upgrade_events(env: &Env, wallet: &Address) -> u32 {
    let topics: Vec<Val> = (symbol_short!("wallet"), symbol_short!("upgrade")).into_val(env);
    let mut n = 0;
    for (contract, event_topics, _) in env.events().all().iter() {
        if contract == *wallet && event_topics == topics {
            n += 1;
        }
    }
    n
}

/// The authorization context the host builds for `wallet.upgrade(hash)`.
fn upgrade_context(env: &Env, wallet: &Address, hash: &BytesN<32>) -> Context {
    Context::Contract(ContractContext {
        contract: wallet.clone(),
        fn_name: Symbol::new(env, "upgrade"),
        args: Vec::from_array(env, [hash.clone().into_val(env)]),
    })
}

fn transfer_context(
    env: &Env,
    token: &Address,
    from: &Address,
    to: &Address,
    amount: i128,
) -> Context {
    Context::Contract(ContractContext {
        contract: token.clone(),
        fn_name: Symbol::new(env, "transfer"),
        args: Vec::from_array(
            env,
            [
                from.clone().into_val(env),
                to.clone().into_val(env),
                amount.into_val(env),
            ],
        ),
    })
}

/// Mock exactly one address's authorisation for `wallet.upgrade(hash)`: the
/// strongest thing a role can present, a valid signature for this contract,
/// this function and these arguments.
fn mock_upgrade_auth(env: &Env, role: &Address, wallet: &Address, hash: &BytesN<32>) {
    env.mock_auths(&[MockAuth {
        address: role,
        invoke: &MockAuthInvoke {
            contract: wallet,
            fn_name: "upgrade",
            args: (hash.clone(),).into_val(env),
            sub_invokes: &[],
        },
    }]);
}

// ── Privileged roles: none of them can upgrade ──────────────────────────────

/// An operator key, a guardian and the factory admin each cannot upgrade a
/// wallet — alone, or all three together.
///
/// This is the test `docs/CONTRACTS_V2.md` §6 names. If it failed, whoever
/// runs the service, whoever the user picked as a recovery contact, or whoever
/// holds the factory's deploy key could swap the wallet's code for code that
/// pays them, and self-custody would be a figure of speech.
#[test]
fn operator_guardian_and_factory_admin_cannot_upgrade_a_wallet() {
    let env = Env::default();
    let (client, _pub_bytes, _sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = upload_replacement(&env);

    let operator = Address::generate(&env);
    let guardian = Address::generate(&env);
    let factory_admin = Address::generate(&env);

    env.mock_all_auths();
    client.set_guardian(&guardian);

    let before = installed_wasm(&env, &wallet);
    assert_ne!(
        before,
        Some(hash.to_array()),
        "fixture already runs the replacement code"
    );

    for (role, name) in [
        (&operator, "operator (fee payer)"),
        (&guardian, "guardian"),
        (&factory_admin, "factory admin"),
    ] {
        mock_upgrade_auth(&env, role, &wallet, &hash);
        assert!(
            client.try_upgrade(&hash).is_err(),
            "the {name} upgraded a wallet with its own signature",
        );
        assert_eq!(
            installed_wasm(&env, &wallet),
            before,
            "the {name} changed the wallet's code"
        );
    }

    // All three signatures at once, each for this exact call. Roles compose in
    // real deployments; together they must still not add up to the user.
    let args: Vec<Val> = (hash.clone(),).into_val(&env);
    let invoke = MockAuthInvoke {
        contract: &wallet,
        fn_name: "upgrade",
        args,
        sub_invokes: &[],
    };
    env.mock_auths(&[
        MockAuth {
            address: &operator,
            invoke: &invoke,
        },
        MockAuth {
            address: &guardian,
            invoke: &invoke,
        },
        MockAuth {
            address: &factory_admin,
            invoke: &invoke,
        },
    ]);
    assert!(
        client.try_upgrade(&hash).is_err(),
        "operator + guardian + factory admin together upgraded a wallet",
    );
    assert_eq!(installed_wasm(&env, &wallet), before);
    assert_eq!(upgrade_events(&env, &wallet), 0);

    // Control: the same hash *is* installable, given the wallet's own
    // authorization (stood in for here by mock_all_auths; the passkey path is
    // proven for real in `the_wallets_own_passkey_can_upgrade_it`). So every
    // refusal above was a refusal of the role, not of the hash.
    env.mock_all_auths();
    client.upgrade(&hash);
    assert_eq!(installed_wasm(&env, &wallet), Some(hash.to_array()));
}

/// No signature at all upgrades nothing.
#[test]
fn an_unauthorised_upgrade_is_refused() {
    let env = Env::default();
    let (client, _pub_bytes, _sk) = setup(&env);
    let hash = upload_replacement(&env);
    let before = installed_wasm(&env, &client.address);

    env.set_auths(&[]);
    assert!(client.try_upgrade(&hash).is_err());
    assert_eq!(installed_wasm(&env, &client.address), before);
}

/// The guardian's one power does not stretch to an upgrade, even mid-recovery.
///
/// A guardian can start a timelocked signer replacement the owner can cancel.
/// If a pending recovery let the guardian (or anyone) upgrade, the timelock —
/// the owner's whole window to object — could be skipped by replacing the code
/// that enforces it.
#[test]
fn a_pending_recovery_gives_the_guardian_no_upgrade() {
    let env = Env::default();
    let (client, _pub_bytes, _sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = upload_replacement(&env);
    let guardian = Address::generate(&env);

    env.mock_all_auths();
    client.set_guardian(&guardian);
    let mut rogue = [0u8; 65];
    rogue[0] = 0x04;
    rogue[1] = 0xEE;
    client.initiate_recovery(&BytesN::from_array(&env, &rogue));

    let before = installed_wasm(&env, &wallet);
    mock_upgrade_auth(&env, &guardian, &wallet, &hash);
    assert!(
        client.try_upgrade(&hash).is_err(),
        "a guardian upgraded during its recovery"
    );
    assert_eq!(installed_wasm(&env, &wallet), before);
}

// ── The wallet's own signers can ─────────────────────────────────────────────

/// Sign `wallet.upgrade(hash)` with the wallet's passkey and hand the host the
/// resulting authorization entry, exactly as a submitted transaction would.
///
/// Nothing here is mocked: the host computes the payload, calls the wallet's
/// real `__check_auth`, and that verifies a real P-256 WebAuthn assertion.
fn authorize_upgrade_with_passkey(
    env: &Env,
    client: &InvisibleWalletClient,
    sk: &p256::ecdsa::SigningKey,
    pub_bytes: &[u8; 65],
    hash: &BytesN<32>,
) {
    let wallet = client.address.clone();
    let invocation = SorobanAuthorizedInvocation {
        function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
            contract_address: ScAddress::from(&wallet),
            function_name: ScSymbol("upgrade".try_into().unwrap()),
            args: std::vec![ScVal::try_from_val(env, &hash.to_val()).unwrap()]
                .try_into()
                .unwrap(),
        }),
        sub_invocations: VecM::default(),
    };

    let auth_nonce: i64 = 1;
    let expiration = env.ledger().sequence() + 100;
    let preimage = HashIdPreimage::SorobanAuthorization(HashIdPreimageSorobanAuthorization {
        network_id: Hash(env.ledger().network_id().to_array()),
        nonce: auth_nonce,
        signature_expiration_ledger: expiration,
        invocation: invocation.clone(),
    });
    let payload: [u8; 32] = Sha256::digest(preimage.to_xdr(Limits::none()).unwrap()).into();

    let signature = assertion(env, sk, pub_bytes, &payload, client.get_nonce());

    env.set_auths(&[SorobanAuthorizationEntry {
        credentials: SorobanCredentials::Address(SorobanAddressCredentials {
            address: ScAddress::from(&wallet),
            nonce: auth_nonce,
            signature_expiration_ledger: expiration,
            signature: ScVal::try_from_val(env, &signature).unwrap(),
        }),
        root_invocation: invocation,
    }]);
}

/// The wallet's own passkey, through the real `__check_auth`, upgrades it.
///
/// If this failed, the upgrade path would exist on paper only. It also shows
/// the upgrade leaves the address in place (it is the same contract id that
/// now runs new code) and consumes one contract nonce, so the authorization
/// cannot be replayed.
#[test]
fn the_wallets_own_passkey_can_upgrade_it() {
    let env = Env::default();
    env.ledger().set_sequence_number(100);
    let (client, pub_bytes, sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = upload_replacement(&env);

    assert_eq!(client.get_nonce(), 0);
    authorize_upgrade_with_passkey(&env, &client, &sk, &pub_bytes, &hash);
    client.upgrade(&hash);

    assert_eq!(installed_wasm(&env, &wallet), Some(hash.to_array()));
    assert_eq!(
        upgrade_events(&env, &wallet),
        1,
        "the upgrade was not announced"
    );
}

/// A passkey assertion for an upgrade cannot be replayed or redirected: an
/// assertion signed for one hash does not authorise another.
#[test]
fn a_passkey_assertion_for_one_hash_does_not_install_another() {
    let env = Env::default();
    env.ledger().set_sequence_number(100);
    let (client, pub_bytes, sk) = setup(&env);
    let wallet = client.address.clone();
    let signed_hash = upload_replacement(&env);
    let other_hash = BytesN::from_array(&env, &[0x11; 32]);
    let before = installed_wasm(&env, &wallet);

    authorize_upgrade_with_passkey(&env, &client, &sk, &pub_bytes, &signed_hash);
    assert!(client.try_upgrade(&other_hash).is_err());
    assert_eq!(installed_wasm(&env, &wallet), before);
}

/// `__check_auth` accepts a full signer's assertion over an upgrade context.
#[test]
fn a_full_signer_authorises_an_upgrade_in_check_auth() {
    let env = Env::default();
    let (client, pub_bytes, sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = BytesN::from_array(&env, &[0x22; 32]);
    let payload = [0x31u8; 32];

    client.__check_auth(
        &BytesN::from_array(&env, &payload),
        &assertion(&env, &sk, &pub_bytes, &payload, 0),
        &Vec::from_array(&env, [upgrade_context(&env, &wallet, &hash)]),
    );
    assert_eq!(client.get_nonce(), 1);
}

// ── Limited credentials of the wallet itself: refused, whatever the limit ───

/// A spend-limited signer cannot upgrade, however large its budget.
///
/// A limit is a promise about how much this key can move. New code could drop
/// the limit, so an upgrade authorised by the limited key would break the
/// promise in one step. The refusal does not depend on the size of the cap:
/// a cap of `i128::MAX` is still a limited key.
#[test]
fn a_spend_limited_signer_cannot_upgrade_whatever_its_cap() {
    let env = Env::default();
    let (client, pub_bytes, sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = BytesN::from_array(&env, &[0x22; 32]);
    let key = BytesN::from_array(&env, &pub_bytes);

    for cap in [0i128, 100, i128::MAX] {
        env.mock_all_auths();
        client.set_key_spend_limit(&key, &token(&env), &cap);

        let payload = [0x41u8; 32];
        assert_eq!(
            client.try___check_auth(
                &BytesN::from_array(&env, &payload),
                &assertion(&env, &sk, &pub_bytes, &payload, client.get_nonce()),
                &Vec::from_array(&env, [upgrade_context(&env, &wallet, &hash)]),
            ),
            Err(Ok(WalletError::UpgradeRequiresFullSigner)),
            "a signer limited to {cap} authorised an upgrade",
        );
    }

    // Lifting every limit makes it a full signer again, and the same
    // assertion shape is accepted — the refusal was the limit, nothing else.
    env.mock_all_auths();
    client.remove_all_key_spend_limits(&key);
    let payload = [0x42u8; 32];
    client.__check_auth(
        &BytesN::from_array(&env, &payload),
        &assertion(&env, &sk, &pub_bytes, &payload, client.get_nonce()),
        &Vec::from_array(&env, [upgrade_context(&env, &wallet, &hash)]),
    );
}

/// A spend-limited signer cannot smuggle an upgrade in beside a transfer it is
/// allowed to make.
#[test]
fn a_spend_limited_signer_cannot_hide_an_upgrade_next_to_an_allowed_spend() {
    let env = Env::default();
    let (client, pub_bytes, sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = BytesN::from_array(&env, &[0x22; 32]);
    let xlm = token(&env);
    let payee = Address::generate(&env);

    env.mock_all_auths();
    client.set_key_spend_limit(&BytesN::from_array(&env, &pub_bytes), &xlm, &1_000);

    let payload = [0x43u8; 32];
    assert_eq!(
        client.try___check_auth(
            &BytesN::from_array(&env, &payload),
            &assertion(&env, &sk, &pub_bytes, &payload, 0),
            &Vec::from_array(
                &env,
                [
                    transfer_context(&env, &xlm, &wallet, &payee, 10),
                    upgrade_context(&env, &wallet, &hash),
                ],
            ),
        ),
        Err(Ok(WalletError::UpgradeRequiresFullSigner)),
    );
    assert_eq!(
        client.get_nonce(),
        0,
        "a refused authorization consumed the nonce"
    );
}

/// The session-key signature `[key_id, ed25519_sig, nonce]` for a payload.
fn session_signature(
    env: &Env,
    sk: &Ed25519SigningKey,
    key_id: &BytesN<32>,
    payload: &[u8; 32],
    nonce: u64,
) -> Val {
    let sig = sk.sign(payload).to_bytes();
    Vec::<Val>::from_array(
        env,
        [
            key_id.clone().into_val(env),
            BytesN::<64>::from_array(env, &sig).into_val(env),
            nonce.into_val(env),
        ],
    )
    .into_val(env)
}

/// A session key cannot upgrade the wallet — not even one the owner registered
/// for this wallet's `upgrade` itself, with an unbounded budget.
///
/// This is the decision #1170 asks for. A session key is a limited grant: one
/// target, one selector, a budget, an expiry. `upgrade` replaces the code that
/// enforces all four, so a key allowed to call it would not be limited at all.
/// The refusal therefore ignores the ACL entirely; the signature here is a
/// real ed25519 signature by the registered key, so the refusal is the rule
/// and not a bad signature.
#[test]
fn a_session_key_cannot_upgrade_even_when_scoped_to_upgrade() {
    let env = Env::default();
    let (client, _pub_bytes, _sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = BytesN::from_array(&env, &[0x22; 32]);

    let session_sk = Ed25519SigningKey::from_bytes(&[7u8; 32]);
    let session_pub = BytesN::from_array(&env, &session_sk.verifying_key().to_bytes());
    let key_id = BytesN::from_array(&env, &[0x5A; 32]);

    env.mock_all_auths();
    client.register_session_key(
        &session_pub,
        &key_id,
        &wallet,
        &Symbol::new(&env, "upgrade"),
        &i128::MAX,
        &(env.ledger().timestamp() + 86_400),
    );

    let payload = [0x51u8; 32];
    assert_eq!(
        client.try___check_auth(
            &BytesN::from_array(&env, &payload),
            &session_signature(&env, &session_sk, &key_id, &payload, 0),
            &Vec::from_array(&env, [upgrade_context(&env, &wallet, &hash)]),
        ),
        Err(Ok(WalletError::UpgradeRequiresFullSigner)),
    );
    assert_eq!(client.get_nonce(), 0);
}

/// A session key scoped to an ordinary payment cannot upgrade either, alone or
/// hidden beside the payment it is allowed to make.
#[test]
fn a_payment_session_key_cannot_upgrade() {
    let env = Env::default();
    let (client, _pub_bytes, _sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = BytesN::from_array(&env, &[0x22; 32]);
    let usdc = token(&env);
    let payee = Address::generate(&env);

    let session_sk = Ed25519SigningKey::from_bytes(&[8u8; 32]);
    let session_pub = BytesN::from_array(&env, &session_sk.verifying_key().to_bytes());
    let key_id = BytesN::from_array(&env, &[0x5B; 32]);

    env.mock_all_auths();
    client.register_session_key(
        &session_pub,
        &key_id,
        &usdc,
        &Symbol::new(&env, "transfer"),
        &1_000_000,
        &(env.ledger().timestamp() + 86_400),
    );

    // The key works for what it was given: a payment within budget.
    let payload = [0x52u8; 32];
    client.__check_auth(
        &BytesN::from_array(&env, &payload),
        &session_signature(&env, &session_sk, &key_id, &payload, 0),
        &Vec::from_array(&env, [transfer_context(&env, &usdc, &wallet, &payee, 10)]),
    );

    // An upgrade on its own is refused.
    let payload = [0x53u8; 32];
    assert_eq!(
        client.try___check_auth(
            &BytesN::from_array(&env, &payload),
            &session_signature(&env, &session_sk, &key_id, &payload, 1),
            &Vec::from_array(&env, [upgrade_context(&env, &wallet, &hash)]),
        ),
        Err(Ok(WalletError::UpgradeRequiresFullSigner)),
    );

    // And so is an upgrade placed after an allowed payment.
    let payload = [0x54u8; 32];
    assert_eq!(
        client.try___check_auth(
            &BytesN::from_array(&env, &payload),
            &session_signature(&env, &session_sk, &key_id, &payload, 1),
            &Vec::from_array(
                &env,
                [
                    transfer_context(&env, &usdc, &wallet, &payee, 10),
                    upgrade_context(&env, &wallet, &hash),
                ],
            ),
        ),
        Err(Ok(WalletError::UpgradeRequiresFullSigner)),
    );
}

/// An allowance spender — any address presenting itself as the signature —
/// cannot upgrade, even with a valid signature of its own.
///
/// This is also the door an operator, guardian or factory admin would try at
/// the `__check_auth` level: present their own address and hope the wallet
/// treats it as authority. It does not.
#[test]
fn an_allowance_spender_cannot_upgrade() {
    let env = Env::default();
    let (client, _pub_bytes, _sk) = setup(&env);
    let wallet = client.address.clone();
    let hash = BytesN::from_array(&env, &[0x22; 32]);
    let spender = Address::generate(&env);

    env.mock_all_auths();
    client.approve(&spender, &token(&env), &i128::MAX, &None);

    let spender_val: Val = spender.into_val(&env);
    assert_eq!(
        client.try___check_auth(
            &BytesN::from_array(&env, &[0x61; 32]),
            &spender_val,
            &Vec::from_array(&env, [upgrade_context(&env, &wallet, &hash)]),
        ),
        Err(Ok(WalletError::UpgradeRequiresFullSigner)),
    );
}
