#[test]
fn sum_metrics_adds_every_field_of_every_metric() {
    let first = numbered_metrics(1);
    let second = numbered_metrics(100);
    let total = sum_metrics(&[&first, &second]).unwrap();
    assert_eq!(total, numbered_metrics(101));
}

#[test]
fn sum_metrics_of_no_metrics_is_zero() {
    let total = sum_metrics(&[]).unwrap();
    assert_eq!(total, SpendMetrics::default());
}

#[test]
fn sum_metrics_of_one_metric_is_that_metric() {
    let metric = numbered_metrics(7);
    let total = sum_metrics(&[&metric]).unwrap();
    assert_eq!(total, numbered_metrics(7));
}

#[test]
fn sum_metrics_with_an_overflowing_count_is_an_error() {
    let mut high = SpendMetrics::default();
    high.prompt_tokens = i64::MAX;
    let mut one = SpendMetrics::default();
    one.prompt_tokens = 1;
    let error = sum_metrics(&[&high, &one]).err().unwrap();
    assert_eq!(error, MetricsError::Overflow);
}

#[test]
fn sum_metrics_with_an_underflowing_count_is_an_error() {
    let mut low = SpendMetrics::default();
    low.failed_requests = i64::MIN;
    let mut minus_one = SpendMetrics::default();
    minus_one.failed_requests = -1;
    let error = sum_metrics(&[&low, &minus_one]).err().unwrap();
    assert_eq!(error, MetricsError::Overflow);
}

#[test]
fn sum_metrics_with_an_overflowing_amount_is_an_error() {
    let mut high = SpendMetrics::default();
    high.spend = Decimal::MAX;
    let error = sum_metrics(&[&high, &high]).err().unwrap();
    assert_eq!(error, MetricsError::Overflow);
}
