//! Integer money math. Mirrors src/lib/desk/math.ts in the web app line for line.
use crate::errors::DeskError;
use crate::state::BPS;
use anchor_lang::prelude::*;

const PICO_PER_MICRO: u128 = 1_000_000;

fn pow10(d: u8) -> u128 {
    10u128.pow(d as u32)
}

fn ceil_div(a: u128, b: u128) -> Result<u128> {
    require!(b > 0, DeskError::MathOverflow);
    Ok(if a == 0 { 0 } else { (a + b - 1) / b })
}

fn to_u64(x: u128) -> Result<u64> {
    u64::try_from(x).map_err(|_| error!(DeskError::MathOverflow))
}

/// Value in micro-USDC of `amount` base units at `price_pico` per whole Rune.
pub fn value(amount: u64, decimals: u8, price_pico: u64) -> Result<u64> {
    to_u64((amount as u128) * (price_pico as u128) / (pow10(decimals) * PICO_PER_MICRO))
}

/// Base units worth at least `micro` at `price_pico`.
pub fn units_for_value(micro: u64, decimals: u8, price_pico: u64) -> Result<u64> {
    require!(price_pico > 0, DeskError::NoPrice);
    to_u64(ceil_div((micro as u128) * pow10(decimals) * PICO_PER_MICRO, price_pico as u128)?)
}

pub fn bps_of(x: u64, bps: u16) -> u64 {
    ((x as u128) * (bps as u128) / (BPS as u128)) as u64
}

pub fn bps_of_ceil(x: u64, bps: u16) -> Result<u64> {
    to_u64(ceil_div((x as u128) * (bps as u128), BPS as u128)?)
}

/// debt / value in basis points. No value counts as fully used.
pub fn ratio_bps(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        return if part > 0 { u64::MAX } else { 0 };
    }
    ((part as u128) * (BPS as u128) / (whole as u128)) as u64
}

pub struct Order {
    pub fee: u64,
    pub sell: u64,
    pub keep: u64,
}

/// Sell only enough to cover `owed` plus the liquidation fee, sized at the price less the haircut.
pub fn liquidation_order(
    owed: u64,
    amount: u64,
    decimals: u8,
    price_pico: u64,
    fee_bps: u16,
    haircut_bps: u16,
) -> Result<Order> {
    let fee = bps_of_ceil(owed, fee_bps)?;
    let target = owed.checked_add(fee).ok_or(DeskError::MathOverflow)?;
    let sizing = to_u64((price_pico as u128) * ((BPS - haircut_bps as u64) as u128) / (BPS as u128))?;
    let need = units_for_value(target, decimals, sizing)?;
    let sell = need.min(amount);
    Ok(Order { fee, sell, keep: amount - sell })
}

pub struct Settlement {
    pub to_debt: u64,
    pub to_fee: u64,
    pub cash_to_owner: u64,
    pub shortfall: u64,
}

/// Proceeds pay the debt first, then the fee. The rest goes back to the owner.
pub fn settle(owed: u64, fee: u64, proceeds: u64) -> Settlement {
    let to_debt = proceeds.min(owed);
    let after = proceeds - to_debt;
    let to_fee = after.min(fee);
    Settlement { to_debt, to_fee, cash_to_owner: after - to_fee, shortfall: owed - to_debt }
}

/// LP shares minted for `assets`. The first deposit mints one share per micro-USDC.
pub fn shares_for_deposit(assets: u64, supply: u64, pool_assets: u64) -> Result<u64> {
    if supply == 0 || pool_assets == 0 {
        return Ok(assets);
    }
    to_u64((assets as u128) * (supply as u128) / (pool_assets as u128))
}

pub fn assets_for_shares(shares: u64, supply: u64, pool_assets: u64) -> Result<u64> {
    if supply == 0 {
        return Ok(0);
    }
    to_u64((shares as u128) * (pool_assets as u128) / (supply as u128))
}
