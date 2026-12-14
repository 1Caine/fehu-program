//! Reads a price straight from pool accounts, so a reported price can be checked against the market
//! without trusting whoever reported it. src/lib/chain/pools.ts does the same arithmetic off chain.
use crate::errors::DeskError;
use crate::state::*;
use anchor_lang::prelude::*;

const ONE: u128 = 1 << 64;
pub const DLMM_ID: Pubkey = pubkey!("LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo");
pub const WHIRLPOOL_ID: Pubkey = pubkey!("whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc");

pub const KIND_NONE: u8 = 0;
/// Two token accounts of a constant product pool: `a` holds the priced token, `b` the quote token.
pub const KIND_VAULTS: u8 = 1;
/// A Meteora DLMM pair. The price is token Y per token X.
pub const KIND_DLMM: u8 = 2;
/// An Orca Whirlpool. The price is token B per token A.
pub const KIND_WHIRLPOOL: u8 = 3;
/// A pump AMM pool: `a` is the pool account, and its two vaults follow it, base first. The price is
/// quote per base, on the quote vault balance plus the pool's signed virtual quote reserves.
pub const KIND_PUMP: u8 = 4;
pub const PUMP_AMM_ID: Pubkey = pubkey!("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA");
const PUMP_BASE_VAULT: usize = 139;
const PUMP_QUOTE_VAULT: usize = 171;
const PUMP_VIRTUAL_QUOTE: usize = 245;

const TOKEN_AMOUNT: usize = 64;
const DLMM_ACTIVE_ID: usize = 76;
const DLMM_BIN_STEP: usize = 80;
const WHIRLPOOL_SQRT_PRICE: usize = 65;

/// (a * b) >> 64 for 64.64 fixed point numbers, without a 256-bit type.
fn mul_q64(a: u128, b: u128) -> Result<u128> {
    let (a1, a0) = (a >> 64, a & (ONE - 1));
    let (b1, b0) = (b >> 64, b & (ONE - 1));
    let top = a1.checked_mul(b1).ok_or(DeskError::MathOverflow)?;
    require!(top >> 64 == 0, DeskError::MathOverflow);
    (top << 64)
        .checked_add(a1 * b0)
        .and_then(|v| v.checked_add(a0 * b1))
        .and_then(|v| v.checked_add((a0 * b0) >> 64))
        .ok_or_else(|| error!(DeskError::MathOverflow))
}

fn inv(x: u128) -> Result<u128> {
    require!(x > 0, DeskError::NoPrice);
    Ok(u128::MAX / x)
}

/// (1 + step / 10000) ^ id as 64.64 fixed point, the way a DLMM bin is priced.
pub fn bin_price(step: u16, id: i32) -> Result<u128> {
    let mut base = ONE + ((step as u128) << 64) / 10_000;
    let mut invert = id < 0;
    let mut e = id.unsigned_abs();
    require!(e < 0x80000, DeskError::NoPrice);
    // Work with a base below one so the running product never overflows.
    if base >= ONE {
        base = u128::MAX / base;
        invert = !invert;
    }
    let mut result = ONE;
    while e > 0 {
        if e & 1 == 1 {
            result = mul_q64(result, base)?;
        }
        base = mul_q64(base, base)?;
        e >>= 1;
    }
    if invert {
        inv(result)
    } else {
        Ok(result)
    }
}

fn u64_at(data: &[u8], at: usize) -> Result<u64> {
    let b = data.get(at..at + 8).ok_or(DeskError::NoPrice)?;
    Ok(u64::from_le_bytes(b.try_into().unwrap()))
}

fn is_token_account(a: &AccountInfo) -> bool {
    a.owner == &anchor_spl::token::ID || a.owner == &anchor_spl::token_2022::ID
}

/// Raw units of the quote token per raw unit of the priced token, as 64.64 fixed point.
fn hop_ratio<'a, 'info: 'a>(hop: &Hop, accounts: &mut impl Iterator<Item = &'a AccountInfo<'info>>) -> Result<u128> {
    let a = accounts.next().ok_or(DeskError::NoPool)?;
    require_keys_eq!(a.key(), hop.a, DeskError::NoPool);
    let r = match hop.kind {
        KIND_VAULTS => {
            let b = accounts.next().ok_or(DeskError::NoPool)?;
            require_keys_eq!(b.key(), hop.b, DeskError::NoPool);
            require!(is_token_account(a) && is_token_account(b), DeskError::NoPool);
            let base = u64_at(&a.try_borrow_data()?, TOKEN_AMOUNT)?;
            let quote = u64_at(&b.try_borrow_data()?, TOKEN_AMOUNT)?;
            require!(base > 0, DeskError::NoPrice);
            ((quote as u128) << 64) / base as u128
        }
        KIND_DLMM => {
            require_keys_eq!(*a.owner, DLMM_ID, DeskError::NoPool);
            let data = a.try_borrow_data()?;
            let id = data.get(DLMM_ACTIVE_ID..DLMM_ACTIVE_ID + 4).ok_or(DeskError::NoPrice)?;
            let step = data.get(DLMM_BIN_STEP..DLMM_BIN_STEP + 2).ok_or(DeskError::NoPrice)?;
            bin_price(u16::from_le_bytes(step.try_into().unwrap()), i32::from_le_bytes(id.try_into().unwrap()))?
        }
        KIND_WHIRLPOOL => {
            require_keys_eq!(*a.owner, WHIRLPOOL_ID, DeskError::NoPool);
            let data = a.try_borrow_data()?;
            let s = data.get(WHIRLPOOL_SQRT_PRICE..WHIRLPOOL_SQRT_PRICE + 16).ok_or(DeskError::NoPrice)?;
            let s = u128::from_le_bytes(s.try_into().unwrap());
            mul_q64(s, s)?
        }
        KIND_PUMP => {
            require_keys_eq!(*a.owner, PUMP_AMM_ID, DeskError::NoPool);
            let base = accounts.next().ok_or(DeskError::NoPool)?;
            let quote = accounts.next().ok_or(DeskError::NoPool)?;
            let data = a.try_borrow_data()?;
            let base_key = data.get(PUMP_BASE_VAULT..PUMP_BASE_VAULT + 32).ok_or(DeskError::NoPool)?;
            let quote_key = data.get(PUMP_QUOTE_VAULT..PUMP_QUOTE_VAULT + 32).ok_or(DeskError::NoPool)?;
            require!(base.key().as_ref() == base_key && quote.key().as_ref() == quote_key, DeskError::NoPool);
            require!(is_token_account(base) && is_token_account(quote), DeskError::NoPool);
            // Pools written before the field existed are shorter: no virtual reserves.
            let virtual_quote = match data.get(PUMP_VIRTUAL_QUOTE..PUMP_VIRTUAL_QUOTE + 16) {
                Some(b) => i128::from_le_bytes(b.try_into().unwrap()),
                None => 0,
            };
            let base_amount = u64_at(&base.try_borrow_data()?, TOKEN_AMOUNT)?;
            let quote_amount = u64_at(&quote.try_borrow_data()?, TOKEN_AMOUNT)?;
            let effective = (quote_amount as i128).checked_add(virtual_quote).ok_or(DeskError::NoPrice)?;
            require!(base_amount > 0 && effective > 0 && effective <= u64::MAX as i128, DeskError::NoPrice);
            ((effective as u128) << 64) / base_amount as u128
        }
        _ => return err!(DeskError::NoPool),
    };
    if hop.invert {
        inv(r)
    } else {
        Ok(r)
    }
}

/// How many accounts a path reads: three for a pump pool, two for a pair of vaults, one for any other pool.
pub fn accounts_used(hops: &[Hop; 2]) -> usize {
    hops.iter()
        .filter(|h| h.kind != KIND_NONE)
        .map(|h| match h.kind {
            KIND_PUMP => 3,
            KIND_VAULTS => 2,
            _ => 1,
        })
        .sum()
}

/// Pico USD per whole Rune, read from the collateral's pool path. The path must end in USDC.
pub fn path_price(hops: &[Hop; 2], decimals: u8, accounts: &[AccountInfo]) -> Result<u64> {
    let mut it = accounts.iter();
    let mut total = ONE;
    let mut used = 0;
    for hop in hops.iter().filter(|h| h.kind != KIND_NONE) {
        total = mul_q64(total, hop_ratio(hop, &mut it)?)?;
        used += 1;
    }
    require!(used > 0, DeskError::NoPool);
    let scale = 10u128.checked_pow(decimals as u32 + 6).ok_or(DeskError::MathOverflow)?;
    let price = total.checked_mul(scale).ok_or(DeskError::MathOverflow)? >> 64;
    let price = u64::try_from(price).map_err(|_| error!(DeskError::MathOverflow))?;
    require!(price > 0, DeskError::NoPrice);
    Ok(price)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Values printed by src/lib/chain/pools.ts for the same inputs.
    #[test]
    fn bin_price_matches_the_typescript_reader() {
        assert_eq!(bin_price(100, -198).unwrap(), BIN_100_NEG_198);
        assert_eq!(bin_price(25, 4_321).unwrap(), BIN_25_POS_4321);
        assert_eq!(bin_price(1, 0).unwrap(), ONE - 1);
    }

    #[test]
    fn mul_handles_large_square_roots() {
        // sqrt price of 2^32 (price 2^64) squared is 2^64 in 64.64, which is 2^128: too large.
        assert!(mul_q64(1 << 96, 1 << 96).is_err());
        assert_eq!(mul_q64(3 << 64, 5 << 64).unwrap(), 15 << 64);
        assert_eq!(mul_q64(ONE / 2, ONE / 2).unwrap(), ONE / 4);
    }

    const BIN_100_NEG_198: u128 = 2572099195313516781;
    const BIN_25_POS_4321: u128 = 894398961294524253125800;
}
