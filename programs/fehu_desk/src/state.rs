use anchor_lang::prelude::*;

pub const BPS: u64 = 10_000;
pub const DAY: i64 = 86_400;
pub const WEEK: i64 = 7 * DAY;
/// A price signed by the oracle or keeper is accepted for this many seconds.
pub const PRICE_MAX_AGE: i64 = 120;
/// Smallest first deposit into the LP pool, in micro-USDC.
pub const MIN_FIRST_DEPOSIT: u64 = 1_000_000;

/// Most steps the per-wallet loan limit can have.
pub const MAX_TIERS: usize = 6;
/// Most loans one wallet can have open at once.
pub const MAX_OPEN_LOANS: usize = 8;
/// 2% of the loan amount.
pub const DEFAULT_COMMISSION_BPS: u16 = 200;
/// The smallest loan that goes with the default commission: 20 USDC.
pub const DEFAULT_MIN_LOAN: u64 = 20_000_000;
pub const MAX_COMMISSION_BPS: u64 = 1_000;

pub const KIND_LOAN: u8 = 0;
pub const KIND_PLAN: u8 = 1;

pub const STATUS_PENDING: u8 = 0;
pub const STATUS_ACTIVE: u8 = 1;
pub const STATUS_REPAID: u8 = 2;
pub const STATUS_LIQUIDATING: u8 = 3;
pub const STATUS_LIQUIDATED: u8 = 4;

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, InitSpace, Debug, PartialEq)]
pub struct Params {
    pub max_ltv_bps: u16,
    pub loan_liquidation_bps: u16,
    pub plan_liquidation_bps: u16,
    /// The commission on a cash loan, in basis points of its amount, taken once when the loan opens.
    /// A value above `MAX_COMMISSION_BPS` is the flat fee this field held before. Until the admin saves the
    /// settings again it means the defaults: `DEFAULT_COMMISSION_BPS` and a smallest loan of `DEFAULT_MIN_LOAN`.
    pub commission_bps: u64,
    pub min_loan: u64,
    /// No longer used: the largest loan is the wallet's share of the treasury (see `LoanTiers`).
    pub max_loan: u64,
    pub loan_term_days: u16,
    pub grace_days: u16,
    pub liquidation_fee_bps: u16,
    pub down_payment_bps: u16,
    /// Markup for 4, 8 and 12 week plans.
    pub markup_bps: [u16; 3],
    pub min_purchase: u64,
    pub max_purchase: u64,
    pub lp_markup_share_bps: u16,
    pub lp_fee_share_bps: u16,
    /// Discount on the price when sizing a liquidation sale.
    pub liquidation_haircut_bps: u16,
    /// Largest shortfall of a sale or a pay-later lock against the signed price.
    pub max_slippage_bps: u16,
    /// Largest shortfall of the Runes locked by a plan against its cost at the signed price.
    pub lock_slippage_bps: u16,
    /// Of every unit of protocol revenue: this part goes to the safety buffer,
    pub buffer_share_bps: u16,
    /// this part waits for the $FEHU buyback, and the rest becomes treasury capital.
    pub buyback_share_bps: u16,
    /// No longer used: a Rune is limited by its measured market depth alone.
    pub rune_cap_bps: u16,
    /// A reported price may move this far from the last anchor price per window.
    pub price_move_bps: u16,
    pub price_window_secs: u32,
    /// A reported price may differ this far from the pool price the program reads itself.
    pub pool_band_bps: u16,
    /// How old the keeper's liquidity limit for a Rune may be before new positions stop.
    pub cap_max_age_secs: u32,
}

/// One step of a price path: the pool to read and which side of it is priced.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, InitSpace, Debug, PartialEq, Default)]
pub struct Hop {
    pub kind: u8,
    pub invert: bool,
    pub a: Pubkey,
    pub b: Pubkey,
}

/// One step of the per-wallet loan limit: from this much treasury on, a wallet may borrow this share of it.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, InitSpace, Debug, PartialEq, Default)]
pub struct Tier {
    pub min_treasury: u64,
    pub share_bps: u16,
}

/// The steps in force until the admin stores their own.
pub const DEFAULT_TIERS: [Tier; 5] = [
    Tier { min_treasury: 0, share_bps: 500 },
    Tier { min_treasury: 10_000_000_000, share_bps: 400 },
    Tier { min_treasury: 50_000_000_000, share_bps: 300 },
    Tier { min_treasury: 100_000_000_000, share_bps: 200 },
    Tier { min_treasury: 500_000_000_000, share_bps: 100 },
];

/// Most one wallet may borrow at this treasury size: the share of the step in force, and never less
/// than the limit reached at the top of the step before it. The limit therefore holds when the
/// treasury crosses a threshold and only ever rises as the treasury grows.
pub fn limit_for(tiers: &[Tier], treasury: u64) -> u64 {
    let part = |x: u64, bps: u16| ((x as u128) * (bps as u128) / 10_000) as u64;
    let mut floor = 0u64;
    let mut limit = 0u64;
    for (i, t) in tiers.iter().enumerate() {
        if treasury < t.min_treasury {
            break;
        }
        if i > 0 {
            floor = floor.max(part(t.min_treasury, tiers[i - 1].share_bps));
        }
        limit = floor.max(part(treasury, t.share_bps));
    }
    limit
}

/// The admin's own steps for the per-wallet loan limit. While this account does not exist, `DEFAULT_TIERS` apply.
#[account]
#[derive(InitSpace)]
pub struct LoanTiers {
    pub count: u8,
    pub tiers: [Tier; MAX_TIERS],
    pub bump: u8,
}

/// The loans a wallet has opened that may still be open. Closed ones are dropped the next time it borrows.
#[account]
#[derive(InitSpace)]
pub struct Borrower {
    pub owner: Pubkey,
    pub count: u8,
    pub loans: [u64; MAX_OPEN_LOANS],
    pub bump: u8,
}

/// Protocol revenue cut three ways.
pub struct Shares {
    pub treasury: u64,
    pub buffer: u64,
    pub buyback: u64,
}

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    pub pending_admin: Pubkey,
    /// Signs collateral prices for new loans and plans.
    pub oracle: Pubkey,
    /// Runs liquidations and signs the price it liquidates at.
    pub keeper: Pubkey,
    /// May take accumulated revenue (never capital) for the $FEHU buyback.
    pub buyback: Pubkey,
    /// Where the buyback sends the $FEHU it buys. Shown on the status page.
    pub cold: Pubkey,
    pub usdc_mint: Pubkey,
    pub share_mint: Pubkey,
    /// $FEHU mint, set once by the admin.
    pub fehu_mint: Pubkey,
    pub paused: bool,
    pub params: Params,
    /// USDC in the treasury vault that funds loans. Grows with the treasury's share of revenue.
    pub treasury_idle: u64,
    /// Loan principal currently lent out.
    pub treasury_lent: u64,
    /// Revenue waiting for the $FEHU buyback. Held in the treasury vault, never lent.
    pub treasury_revenue: u64,
    pub revenue_swept: u64,
    /// USDC in the pool vault that belongs to LPs.
    pub pool_idle: u64,
    /// Pay-later principal the pool is still owed.
    pub pool_receivable: u64,
    /// LP shares in existence. While it is zero, the LP cut of fees goes to the treasury.
    pub share_supply: u64,
    pub next_id: u64,
    pub bump: u8,
    pub treasury_bump: u8,
    pub pool_bump: u8,
    pub share_bump: u8,
    /// USDC in the safety buffer vault. Covers liquidation shortfalls before the treasury or LPs.
    pub buffer: u64,
    pub buffer_bump: u8,
    /// All protocol revenue ever booked.
    pub fees_earned: u64,
    /// Shortfalls the buffer has covered so far.
    pub buffer_paid: u64,
}

impl Config {
    pub fn pool_assets(&self) -> u64 {
        self.pool_idle.saturating_add(self.pool_receivable)
    }

    pub fn split(&self, revenue: u64) -> Shares {
        let buffer = crate::math::bps_of(revenue, self.params.buffer_share_bps);
        let buyback = crate::math::bps_of(revenue, self.params.buyback_share_bps);
        Shares { treasury: revenue - buffer - buyback, buffer, buyback }
    }

    pub fn book(&mut self, s: &Shares) {
        self.treasury_idle += s.treasury;
        self.buffer += s.buffer;
        self.treasury_revenue += s.buyback;
        self.fees_earned = self.fees_earned.saturating_add(s.treasury + s.buffer + s.buyback);
    }

    /// The LP part of a fee or markup: nothing while there are no LPs.
    pub fn lp_cut(&self, amount: u64, bps: u16) -> u64 {
        if self.share_supply == 0 {
            0
        } else {
            crate::math::bps_of(amount, bps)
        }
    }
}

#[account]
#[derive(InitSpace)]
pub struct Collateral {
    pub mint: Pubkey,
    pub decimals: u8,
    pub enabled: bool,
    /// No longer used: the measured market depth below is the only limit per Rune.
    pub max_exposure: u64,
    /// Loans and plans out against this Rune.
    pub exposure: u64,
    pub bump: u8,
    /// The loan part of `exposure`.
    pub loan_exposure: u64,
    /// What can be sold within the impact limit, measured by a service wallet. Total debt against the Rune stays under it.
    pub liquidity_cap: u64,
    pub liquidity_cap_at: i64,
    /// Anchor for the price guard: the last anchor price and when it was set.
    pub ref_price: u64,
    pub ref_time: i64,
    /// Where the program reads this Rune's market price itself.
    pub hops: [Hop; 2],
}

/// A loan or a pay-later plan. Every rate it uses is copied in when it opens.
#[account]
#[derive(InitSpace)]
pub struct Position {
    pub id: u64,
    pub kind: u8,
    pub status: u8,
    pub owner: Pubkey,
    pub mint: Pubkey,
    pub decimals: u8,
    /// Runes held in escrow, in base units.
    pub amount: u64,
    /// Loan: USDC lent. Plan: USDC the pool put in after the down payment.
    pub principal: u64,
    /// Principal still owed to the treasury or the pool.
    pub principal_outstanding: u64,
    /// Loan: the commission, already taken when it opened. Plan: the markup.
    pub fee: u64,
    pub fee_bps: u16,
    /// Total to pay: the loan amount, or the plan price.
    pub total: u64,
    pub paid: u64,
    /// Plan only.
    pub cost: u64,
    pub down_payment: u64,
    pub weeks: u8,
    /// Plan only: the least Runes the lock must put in escrow.
    pub min_amount: u64,
    pub exposure: u64,
    pub opened_at: i64,
    /// Loan only.
    pub due_at: i64,
    pub grace_days: u16,
    pub liquidation_bps: u16,
    pub liquidation_fee_bps: u16,
    pub haircut_bps: u16,
    pub max_slippage_bps: u16,
    pub lp_share_bps: u16,
    pub lp_fee_share_bps: u16,
    pub closed_at: i64,
    // Liquidation in progress (begin and settle share one transaction).
    pub liq_sell: u64,
    pub liq_fee: u64,
    pub liq_price_pico: u64,
    pub liq_min_proceeds: u64,
    pub liq_keeper_usdc_before: u64,
    pub liq_keeper_runes_before: u64,
    pub bump: u8,
    pub escrow_bump: u8,
}

impl Position {
    pub fn owed(&self) -> u64 {
        self.total.saturating_sub(self.paid)
    }

    /// Amount due by time `t`: the down payment plus every installment whose week has passed.
    pub fn due_by(&self, t: i64) -> u64 {
        if t < self.opened_at {
            return self.down_payment;
        }
        let weeks_passed = ((t - self.opened_at) / WEEK) as u64;
        let weeks = self.weeks as u64;
        if weeks_passed >= weeks {
            return self.total;
        }
        let each = (self.total - self.down_payment) / weeks;
        self.down_payment + each * weeks_passed
    }
}
