output "bucket_name" {
  description = "Name of the S3 bucket."
  value       = aws_s3_bucket.this.bucket
}

output "bucket_arn" {
  description = "ARN of the S3 bucket."
  value       = aws_s3_bucket.this.arn
}

output "bucket_region" {
  description = "Region the S3 bucket lives in."
  value       = aws_s3_bucket.this.region
}

output "access_key_id" {
  description = "Access key ID for the read/write IAM user."
  value       = aws_iam_access_key.s3_rw.id
}

output "secret_access_key" {
  description = "Secret access key for the read/write IAM user."
  value       = aws_iam_access_key.s3_rw.secret
  sensitive   = true
}
